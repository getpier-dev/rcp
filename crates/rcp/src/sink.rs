//! Checkpoint sinks. Two exist:
//!
//! * `MockPier` writes deliveries to a local directory so tests can observe exactly what
//!   would have left the machine.
//! * `PierHttp` delivers to a Pier server (getpier.dev or another URL) over HTTPS, using the
//!   credentials in `<home>/pier.json`. Only the user's `rcp pier login` writes that file;
//!   adapters and agents never receive the key.
//!
//! Both are idempotent on the checkpoint ID, so a retry after a lost acknowledgment is safe.

use crate::sys;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub enum Delivery {
    /// Newly accepted by the sink; the string is the sink's receipt.
    Accepted(String),
    /// The sink already had this checkpoint (retry after a lost ack), or already holds a
    /// newer one from the same session, which supersedes it.
    AlreadyHad(String),
}

/// What a delivery needs besides the checkpoint itself.
#[derive(Clone, Debug)]
pub struct Target {
    /// The project's name in the sink (for Pier: a project name or git remote).
    pub project: String,
    /// The client that wrote the checkpoint, e.g. "claude-code".
    pub client: String,
}

#[derive(Clone, Debug)]
pub enum Sink {
    Mock(MockPier),
    /// Reads `<home>/pier.json` on every use, so `rcp pier login` takes effect without a restart.
    Pier { home: PathBuf },
}

impl Sink {
    pub fn kind(&self) -> &'static str {
        match self {
            Sink::Mock(_) => "mock",
            Sink::Pier { home } => {
                if PierConfig::load(home).ok().flatten().is_some() {
                    "pier"
                } else {
                    "absent"
                }
            }
        }
    }

    /// The name this project has in the sink: the user's `rcp pier link`, else the RCP project name.
    pub fn project_name(&self, project_id: &str, rcp_name: &str) -> String {
        match self {
            Sink::Mock(_) => rcp_name.to_string(),
            Sink::Pier { home } => PierConfig::load(home)
                .ok()
                .flatten()
                .and_then(|c| c.projects.get(project_id).cloned())
                .unwrap_or_else(|| rcp_name.to_string()),
        }
    }

    pub fn deliver(&self, checkpoint_id: &str, target: &Target, payload: &Value) -> Result<Delivery, String> {
        self.deliver_with(checkpoint_id, target, payload, &mut None)
    }

    // Share the connection pool across a batch, but keep reading the current
    // configuration for each delivery so logout still takes effect immediately.
    pub(crate) fn deliver_with(
        &self, checkpoint_id: &str, target: &Target, payload: &Value, transport: &mut Option<ureq::Agent>,
    ) -> Result<Delivery, String> {
        match self {
            Sink::Mock(m) => m.deliver(checkpoint_id, payload).map_err(|e| e.to_string()),
            Sink::Pier { home } => {
                let cfg = PierConfig::load(home).map_err(|e| e.to_string())?.ok_or("not signed in to Pier: run `rcp pier login`")?;
                let agent = transport.get_or_insert_with(PierHttp::transport).clone();
                PierHttp { cfg, agent }.deliver(checkpoint_id, target, payload)
            }
        }
    }

    /// The project's current shared state in the sink, as markdown. The mock has none.
    pub fn pull(&self, target: &Target) -> Result<Option<String>, String> {
        match self {
            Sink::Mock(m) => Ok(fs::read_to_string(m.dir.join("pull.md")).ok()),
            Sink::Pier { home } => {
                let Some(cfg) = PierConfig::load(home).map_err(|e| e.to_string())? else { return Ok(None) };
                PierHttp::new(cfg).pull(&target.project).map(Some)
            }
        }
    }
}

// ------------------------------------------------------------------ mock

#[derive(Clone, Debug)]
pub struct MockPier {
    pub dir: PathBuf,
}

impl MockPier {
    pub fn new(dir: PathBuf) -> std::io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(MockPier { dir })
    }

    /// Deliver one checkpoint, keyed by its local checkpoint ID so retries are idempotent.
    pub fn deliver(&self, checkpoint_id: &str, payload: &Value) -> std::io::Result<Delivery> {
        let mut log = OpenOptions::new().create(true).append(true).open(self.dir.join("attempts.log"))?;
        writeln!(log, "{checkpoint_id}")?;
        let path = self.dir.join(format!("{checkpoint_id}.json"));
        let receipt = format!("mock-pier:{checkpoint_id}");
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                f.write_all(serde_json::to_string_pretty(payload)?.as_bytes())?;
                f.sync_all()?;
                Ok(Delivery::Accepted(receipt))
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Delivery::AlreadyHad(receipt)),
            Err(e) => Err(e),
        }
    }
}

// ------------------------------------------------------------------ Pier

pub const DEFAULT_PIER_URL: &str = "https://getpier.dev";

/// `<home>/pier.json`, mode 0600. Written only by the user's CLI.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct PierConfig {
    pub url: String,
    pub key: String,
    /// RCP project ID → the project's name in Pier.
    #[serde(default)]
    pub projects: BTreeMap<String, String>,
}

impl std::fmt::Debug for PierConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the key.
        f.debug_struct("PierConfig").field("url", &self.url).field("key", &"<redacted>").field("projects", &self.projects).finish()
    }
}

impl PierConfig {
    pub fn path(home: &Path) -> PathBuf {
        home.join("pier.json")
    }

    fn read(home: &Path) -> std::io::Result<Option<Self>> {
        match fs::read_to_string(Self::path(home)) {
            Ok(s) => serde_json::from_str(&s).map(Some).map_err(std::io::Error::other),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The signed-in configuration, or None. A file without a key is a signed-out one that
    /// still remembers its project links.
    pub fn load(home: &Path) -> std::io::Result<Option<Self>> {
        Ok(Self::read(home)?.filter(|c| !c.key.is_empty()))
    }

    /// Atomic write with owner-only permissions.
    pub fn save(&self, home: &Path) -> std::io::Result<()> {
        fs::create_dir_all(home)?;
        // Windows files are as private as their folder, and rcpd may not have closed it yet.
        #[cfg(windows)]
        sys::private_dir(home)?;
        let tmp = home.join("pier.json.tmp");
        {
            let mut f = sys::private(OpenOptions::new().write(true).create(true).truncate(true)).open(&tmp)?;
            f.write_all(serde_json::to_string_pretty(self).map_err(std::io::Error::other)?.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(tmp, Self::path(home))
    }

    /// Which Pier project each RCP project goes to; kept when the user signs out.
    pub fn links(home: &Path) -> BTreeMap<String, String> {
        Self::read(home).ok().flatten().map(|c| c.projects).unwrap_or_default()
    }

    /// Forget the key. Links stay: without them the next sign-in would deliver to projects
    /// named after local folders instead of the ones the user chose.
    pub fn remove(home: &Path) -> std::io::Result<bool> {
        if let Ok(Some(c)) = Self::read(home) {
            if !c.projects.is_empty() {
                let signed_in = !c.key.is_empty();
                if signed_in {
                    PierConfig { key: String::new(), ..c }.save(home)?;
                }
                return Ok(signed_in);
            }
        }
        match fs::remove_file(Self::path(home)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Sent with every request, so Pier can tell people when their RCP is out of date.
const CLIENT: &str = concat!("rcp/", env!("CARGO_PKG_VERSION"));

pub struct PierHttp {
    cfg: PierConfig,
    agent: ureq::Agent,
}

/// Keys only travel over https, or in the clear to this machine.
pub fn safe_url(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    let Some(rest) = url.strip_prefix("http://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (name, port) = host.split_once(':').unwrap_or((host, "0"));
    matches!(name, "localhost" | "127.0.0.1") && port.parse::<u16>().is_ok()
}

/// Path segment encoding for a project name or git remote.
pub fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// 128 bits of FNV-1a over the checkpoint ID and its content: Pier's "same content" key.
fn content_hash(checkpoint_id: &str, payload: &Value) -> String {
    let body = format!("{checkpoint_id}\n{}", serde_json::to_string(payload).unwrap_or_default());
    let mut a: u64 = 0xcbf29ce484222325;
    let mut b: u64 = 0x84222325cbf29ce4;
    for x in body.bytes() {
        a = (a ^ x as u64).wrapping_mul(0x100000001b3);
        b = (b ^ x as u64).wrapping_mul(0x100000001b3).rotate_left(5);
    }
    format!("{a:016x}{b:016x}")
}

fn items(v: &Value) -> Vec<&Value> {
    v.as_array().map(|a| a.iter().collect()).unwrap_or_default()
}
fn txt(v: &Value) -> String {
    v.get("text").and_then(Value::as_str).unwrap_or_default().to_string()
}

/// An RCP checkpoint as Pier's checkpoint body. Reasons stay structured under `data.rcp`;
/// the flat lists carry them in words so every Pier client can show them. An unknown reason
/// stays unknown: it is never filled in.
pub fn pier_body(checkpoint_id: &str, target: &Target, cp: &Value) -> Value {
    let decisions: Vec<Value> = items(&cp["decisions"])
        .iter()
        .map(|d| json!({"text": txt(d), "why": d.get("why").cloned().unwrap_or(Value::Null), "source": d.get("source")}))
        .collect();
    let tried: Vec<Value> = items(&cp["tried"])
        .iter()
        .map(|t| json!({"text": txt(t), "why_ruled_out": t.get("why_ruled_out").cloned().unwrap_or(Value::Null), "source": t.get("source")}))
        .collect();
    let said = |list: &[Value], key: &str, word: &str| -> Vec<String> {
        list.iter()
            .map(|x| match x[key].as_str() {
                Some(w) if !w.trim().is_empty() => format!("{} ({word}: {w})", x["text"].as_str().unwrap_or_default()),
                _ => format!("{} (no reason recorded)", x["text"].as_str().unwrap_or_default()),
            })
            .collect()
    };
    let recovered = &cp["recovered"];
    let next: Vec<String> = items(&cp["next"]).iter().map(|x| txt(x)).filter(|s| !s.is_empty()).collect();
    json!({
        "project": target.project,
        // Pier shows the first characters of a session, so the distinctive part leads.
        "session": format!("rcp-{}", cp["session_id"].as_str().unwrap_or_default().trim_start_matches("ses_")),
        "seq": cp["revision"].as_i64().unwrap_or(1),
        "hash": content_hash(checkpoint_id, cp),
        "reason": recovered["reason"].as_str().unwrap_or("work"),
        // When the work happened, not when it was found.
        "client_at": recovered.get("through").unwrap_or(&cp["created_at"]),
        "data": {
            "task": cp["goal"],
            "decisions": said(&decisions, "why", "why"),
            "tried": said(&tried, "why_ruled_out", "ruled out because"),
            "verified": items(&cp["verified"]).iter().map(|x| txt(x)).filter(|s| !s.is_empty()).collect::<Vec<_>>(),
            "unverified": items(&cp["unverified"]).iter().map(|x| txt(x)).filter(|s| !s.is_empty()).collect::<Vec<_>>(),
            "next": next.first(),
            "remaining": next.iter().skip(1).collect::<Vec<_>>(),
            "files": recovered.get("files").cloned().unwrap_or_else(|| json!([])),
            "rcp": {"checkpoint_id": checkpoint_id, "revision": cp["revision"], "decisions": decisions, "tried": tried},
        },
    })
}

impl PierHttp {
    pub fn new(cfg: PierConfig) -> Self {
        PierHttp { cfg, agent: Self::transport() }
    }

    fn transport() -> ureq::Agent {
        ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(5)).timeout(Duration::from_secs(15)).build()
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.url.trim_end_matches('/'))
    }

    fn err(e: ureq::Error) -> String {
        match e {
            ureq::Error::Status(code, r) => {
                let body: Value = r.into_json().unwrap_or(Value::Null);
                let msg = body["error"]["message"].as_str().or(body["error"].as_str()).unwrap_or("no detail").to_string();
                match code {
                    401 => format!("Pier rejected the key (401): {msg}. Run `rcp pier login` with a new key."),
                    403 => format!("the key can't do that (403): {msg}. Check the key's scopes and which project it's locked to."),
                    _ => format!("Pier answered {code}: {msg}"),
                }
            }
            ureq::Error::Transport(t) => format!("couldn't reach Pier: {t}"),
        }
    }

    pub fn deliver(&self, checkpoint_id: &str, target: &Target, cp: &Value) -> Result<Delivery, String> {
        let body = pier_body(checkpoint_id, target, cp);
        let r: Value = self
            .agent
            .post(&self.url(&format!("/api/v1/context/{}/checkpoint", enc(&target.project))))
            .set("Authorization", &format!("Bearer {}", self.cfg.key))
            .set("X-Pier-Agent", &format!("{} via rcp", target.client))
            .set("X-Pier-Client", CLIENT)
            .send_json(body)
            .map_err(Self::err)?
            .into_json()
            .map_err(|e| format!("Pier sent a reply that isn't JSON: {e}"))?;
        let receipt = r["receipt"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "Pier did not return a delivery receipt".to_string())?
            .to_owned();
        match r["status"].as_str() {
            Some("saved") => Ok(Delivery::Accepted(receipt)),
            Some("unchanged") | Some("stale") => Ok(Delivery::AlreadyHad(receipt)),
            other => Err(format!("unexpected Pier status {other:?}")),
        }
    }

    pub fn pull(&self, project: &str) -> Result<String, String> {
        let r = self
            .agent
            .get(&self.url(&format!("/api/v1/context/{}", enc(project))))
            .query("format", "md")
            .set("Authorization", &format!("Bearer {}", self.cfg.key))
            .set("X-Pier-Agent", "rcp")
            .set("X-Pier-Client", CLIENT)
            .timeout(Duration::from_secs(4))
            .call()
            .map_err(Self::err)?;
        r.into_string().map_err(|e| e.to_string())
    }

    /// For `rcp pier login`: what the key is, before saving it.
    pub fn whoami(&self) -> Result<Value, String> {
        self.agent
            .get(&self.url("/api/v1/me"))
            .set("Authorization", &format!("Bearer {}", self.cfg.key))
            .set("X-Pier-Client", CLIENT)
            .call()
            .map_err(Self::err)?
            .into_json()
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_keeps_unknown_reasons_unknown() {
        let cp = json!({"session_id": "ses_1", "revision": 2, "goal": "Port parser", "created_at": "2026-12-19T10:00:00Z",
            "decisions": [{"text": "keep the AST", "why": "tools depend on it", "source": "agent_reported"}, {"text": "drop v1", "why": null}],
            "tried": [{"text": "tree-sitter", "why_ruled_out": null}], "next": [{"text": "wire CLI"}, {"text": "docs"}]});
        let b = pier_body("ckpt_1", &Target { project: "github.com/a/b".into(), client: "codex".into() }, &cp);
        assert_eq!(b["session"], "rcp-1");
        assert_eq!(b["seq"], 2);
        assert_eq!(b["data"]["decisions"][0], "keep the AST (why: tools depend on it)");
        assert_eq!(b["data"]["decisions"][1], "drop v1 (no reason recorded)");
        assert_eq!(b["data"]["rcp"]["decisions"][1]["why"], Value::Null);
        assert_eq!(b["data"]["tried"][0], "tree-sitter (no reason recorded)");
        assert_eq!(b["data"]["next"], "wire CLI");
        assert_eq!(b["data"]["remaining"][0], "docs");
        assert_eq!(b["hash"].as_str().unwrap().len(), 32);
        assert_eq!(content_hash("ckpt_1", &cp), content_hash("ckpt_1", &cp));
        assert_ne!(content_hash("ckpt_1", &cp), content_hash("ckpt_2", &cp));
        assert_eq!(enc("github.com/a/b"), "github.com%2Fa%2Fb");
    }

    #[test]
    fn config_never_prints_key() {
        let c = PierConfig { url: "https://x".into(), key: "pier_live_secret".into(), projects: Default::default() };
        assert!(!format!("{c:?}").contains("secret"));
    }

    #[test]
    fn signing_out_keeps_the_project_links() {
        let home = std::env::temp_dir().join(crate::ids::new_id("pier"));
        let c = PierConfig { url: "https://x".into(), key: "pier_k".into(), projects: [("prj_1".to_string(), "github.com/a/b".to_string())].into() };
        c.save(&home).unwrap();
        assert!(PierConfig::remove(&home).unwrap());
        assert!(PierConfig::load(&home).unwrap().is_none(), "signed out");
        assert!(!fs::read_to_string(PierConfig::path(&home)).unwrap_or_default().contains("pier_k"));
        assert_eq!(PierConfig::links(&home).get("prj_1").map(String::as_str), Some("github.com/a/b"));
        assert!(!PierConfig::remove(&home).unwrap(), "already signed out");
        fs::remove_dir_all(home).unwrap();
    }
}
