//! Usage-limit awareness. RCP cannot raise or query a vendor's limits; it reads the
//! limit data each CLI already exposes and uses it for one purpose: make sure work
//! is checkpointed before a limit stops the session, and record when one did.
//!
//! Sources (verified, see README "Usage limits"):
//! * Codex: every hook gets `transcript_path`; the rollout's `token_count` events carry
//!   `rate_limits.{primary,secondary}.{used_percent,window_minutes,resets_at}` and
//!   `rate_limit_reached_type` (non-null once a limit is hit).
//! * Claude Code: hooks get no percentages. `rcp-claude statusline` (opt-in status line
//!   command) caches the status-line `rate_limits` here; the `StopFailure` hook reports
//!   a turn that ended on `rate_limit` / `billing_error` / other API errors.

use crate::client::default_home;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub name: String,
    pub used_percent: f64,
    /// Unix seconds, when known.
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub windows: Vec<Window>,
    /// Set when the CLI says a limit has been reached (Codex `rate_limit_reached_type`).
    pub reached: Option<String>,
}

impl Usage {
    pub fn highest(&self) -> Option<&Window> {
        self.windows.iter().max_by(|a, b| a.used_percent.total_cmp(&b.used_percent))
    }

    pub fn describe(&self) -> String {
        self.windows
            .iter()
            .map(|w| match w.resets_at {
                Some(t) => format!("{} {:.0}% (resets {})", w.name, w.used_percent, crate::time::fmt_time(t * 1000)),
                None => format!("{} {:.0}%", w.name, w.used_percent),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn to_json(&self) -> Value {
        json!({
            "windows": self.windows.iter().map(|w| json!({"name": w.name, "used_percent": w.used_percent, "resets_at": w.resets_at})).collect::<Vec<_>>(),
            "reached": self.reached,
        })
    }

    pub fn from_json(v: &Value) -> Usage {
        let windows = v["windows"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|w| {
                        Some(Window { name: w["name"].as_str()?.into(), used_percent: w["used_percent"].as_f64()?, resets_at: w["resets_at"].as_i64() })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Usage { windows, reached: v["reached"].as_str().map(String::from) }
    }
}

fn window_name(minutes: i64) -> String {
    match minutes {
        300 => "5h".into(),
        10080 => "weekly".into(),
        m if m % 1440 == 0 => format!("{}d", m / 1440),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

/// Codex rollout `rate_limits` object → Usage.
pub fn from_codex_rate_limits(rl: &Value) -> Usage {
    primary_windows(rl)
}

fn primary_windows(rl: &Value) -> Usage {
    let mut u = Usage::default();
    for k in ["primary", "secondary"] {
        let w = &rl[k];
        if let Some(p) = w["used_percent"].as_f64() {
            let name = w["window_minutes"].as_i64().map(window_name).unwrap_or_else(|| k.into());
            u.windows.push(Window { name, used_percent: p, resets_at: w["resets_at"].as_i64() });
        }
    }
    u.reached = rl["rate_limit_reached_type"].as_str().map(String::from);
    u
}

/// Latest `rate_limits` in a Codex rollout. Reads only the file's tail.
pub fn from_codex_rollout(path: &Path) -> Option<Usage> {
    read_rollout(path)
}

fn read_rollout(path: &Path) -> Option<Usage> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(512 * 1024);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    for line in text.lines().rev() {
        if !line.contains("\"rate_limits\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let rl = &v["payload"]["rate_limits"];
        if rl.is_object() {
            return Some(from_codex_rate_limits(rl));
        }
    }
    None
}

/// Claude Code status-line `rate_limits` object → Usage.
pub fn from_claude_rate_limits(rl: &Value) -> Usage {
    let mut u = Usage::default();
    for (k, name) in [("five_hour", "5h"), ("seven_day", "weekly"), ("spend_limit", "spend")] {
        if let Some(p) = rl[k]["used_percentage"].as_f64() {
            u.windows.push(Window { name: name.into(), used_percent: p, resets_at: rl[k]["resets_at"].as_i64() });
        }
    }
    u
}

fn cache_path(client: &str, external_session: &str) -> PathBuf {
    let safe = super::state::safe(external_session);
    default_home().join("usage").join(client).join(format!("{safe}.json"))
}

pub fn cache_write(client: &str, external_session: &str, u: &Usage, observed_ms: i64) {
    let p = cache_path(client, external_session);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let mut v = u.to_json();
    v["observed_at_ms"] = json!(observed_ms);
    let tmp = p.with_extension("tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

/// Cached snapshot, ignored once older than `max_age_ms` or past a window's reset.
pub fn cache_read(client: &str, external_session: &str, now_ms: i64, max_age_ms: i64) -> Option<Usage> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(cache_path(client, external_session)).ok()?).ok()?;
    if now_ms - v["observed_at_ms"].as_i64()? > max_age_ms {
        return None;
    }
    let mut u = Usage::from_json(&v);
    u.windows.retain(|w| w.resets_at.is_none_or(|t| t * 1000 > now_ms));
    Some(u)
}

/// Current usage for a hook input, from whatever this CLI exposes.
pub fn for_hook(client: &str, input: &Value, now_ms: i64) -> Option<Usage> {
    if let Some(rl) = input.get("rate_limits").filter(|v| v.is_object()) {
        if rl.get("primary").is_none() && rl.get("secondary").is_none() {
            let mut u = from_claude_rate_limits(rl);
            u.windows.retain(|w| w.resets_at.is_none_or(|t| t > now_ms / 1000));
            return Some(u);
        }
    }
    if client == "codex" {
        let mut u = if let Some(rl) = input.get("rate_limits").filter(|v| v.is_object()) {
            primary_windows(rl)
        } else {
            let tp = input.get("transcript_path").and_then(Value::as_str)?;
            read_rollout(Path::new(tp))?
        };
        // A snapshot from before a window reset says nothing about now.
        let fullest = u.highest().map(|w| w.used_percent);
        u.windows.retain(|w| w.resets_at.is_none_or(|t| t * 1000 > now_ms));
        // The fullest window is the one that was reached; once it resets, so has the limit.
        if u.highest().map(|w| w.used_percent) != fullest || u.windows.is_empty() {
            u.reached = None;
        }
        return Some(u);
    }
    let ext = input.get("session_id").and_then(Value::as_str)?;
    cache_read(client, ext, now_ms, 30 * 60 * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_and_claude_shapes() {
        let c = from_codex_rate_limits(&json!({"primary": {"used_percent": 91.0, "window_minutes": 300, "resets_at": 1797692023},
            "secondary": {"used_percent": 51.0, "window_minutes": 10080, "resets_at": 1798009690}, "rate_limit_reached_type": null}));
        assert_eq!(c.highest().unwrap().name, "5h");
        assert_eq!(c.reached, None);
        let k = from_claude_rate_limits(&json!({"five_hour": {"used_percentage": 23.5, "resets_at": 1738425600}, "seven_day": {"used_percentage": 41.2}}));
        assert_eq!(k.highest().unwrap().name, "weekly");
        assert!(k.describe().contains("5h 24%"));
    }

    #[test]
    fn a_reached_limit_ends_when_its_window_resets() {
        let f = std::env::temp_dir().join(crate::ids::new_id("rollout"));
        let line = json!({"payload": {"rate_limits": {"primary": {"used_percent": 100.0, "window_minutes": 300, "resets_at": 1000},
            "secondary": {"used_percent": 40.0, "window_minutes": 10080, "resets_at": 9000}, "rate_limit_reached_type": "primary"}}});
        std::fs::write(&f, line.to_string()).unwrap();
        let at = |secs: i64| for_hook("codex", &json!({"transcript_path": f}), secs * 1000).unwrap().reached;
        assert_eq!(at(500).as_deref(), Some("primary"));
        assert_eq!(at(2000), None, "the 5h window reset; weekly is at 40%");
        std::fs::remove_file(f).unwrap();
    }
}
