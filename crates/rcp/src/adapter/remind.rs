//! Ask for a checkpoint in the middle of a long turn. The `Stop` hook only asks when a turn ends,
//! and one turn can take hours.
//!
//! The clock starts at the first file an edit tool changes after the last save. Once that is
//! long enough ago, the next tool result carries one short line, at most once per interval. Until
//! then a tool call only reads the conversation's state file. When the time comes the runtime
//! is asked once, because a checkpoint is saved by another process and not noted in that file.

use super::hook;
use super::profile;
use super::state::{Data, State, RETRY_MS};
use crate::client::Client;
use crate::time::parse_time;
use serde_json::{json, Value};

const MINUTES: f64 = 30.0;

/// `RCP_<APP>_NUDGE_MINUTES`; None when it is off (0).
fn interval_ms() -> Option<i64> {
    let m = profile().env("NUDGE_MINUTES").and_then(|v| v.trim().parse().ok()).filter(|m: &f64| m.is_finite()).unwrap_or(MINUTES);
    (m > 0.0).then_some((m * 60_000.0) as i64)
}

/// An edit tool changed a file. The caller saves the state.
pub(super) fn edited(d: &mut Data, now: i64) {
    d.edited_at = now;
    if d.recent_edits.len() >= 128 { d.recent_edits.remove(0); }
    d.recent_edits.push(now);
    if d.unsaved_since == 0 {
        d.unsaved_since = now;
    }
}

/// As far as this file knows, it is time to ask.
pub(super) fn due(d: &Data, now: i64) -> bool {
    d.greeted
        && d.unsaved_since > 0
        && (now - d.down_at).abs() >= RETRY_MS
        && interval_ms().is_some_and(|every| now - d.unsaved_since.max(d.asked_at) >= every)
}

/// Call only when `due`. Checks when the session last saved, and returns the line for the model if
/// it still has to be asked. `input` names the session as Claude Code's hooks do.
pub(super) fn ask(c: &mut Client, st: &mut State, input: &Value, now: i64) -> Option<String> {
    let text = check(c, &mut st.d, input, now);
    // Without the note that we asked, every tool call would ask again.
    st.save().then_some(text).flatten()
}

fn check(c: &mut Client, d: &mut Data, input: &Value, now: i64) -> Option<String> {
    let sess = match hook::session_for(c, input) {
        Ok(Some(s)) if s["bound"].as_bool().unwrap_or(false) => s,
        // Its folder isn't bound any more.
        Ok(_) => {
            d.unsaved_since = 0;
            return None;
        }
        Err(_) => {
            d.down_at = now;
            return None;
        }
    };
    let sid = sess["id"].as_str()?;
    let Ok(r) = c.call("sessions/unsaved", json!({"session_id": sid})) else {
        d.down_at = now;
        return None;
    };
    let saved = r["sessions"][0]["saved_at"].as_str().and_then(parse_time).unwrap_or(0);
    if saved >= d.unsaved_since {
        d.recent_edits.retain(|&at| at > saved);
        d.unsaved_since = d.recent_edits.first().copied().unwrap_or(if d.edited_at > saved { d.edited_at } else { 0 });
        if !due(d, now) {
            return None;
        }
    }
    d.asked_at = now;
    let minutes = (now - d.unsaved_since) / 60_000;
    hook::record(c, Some(sid), "nudge.checkpoint", false, json!({"at": "tool", "minutes_unsaved": minutes}));
    Some(format!(
        "RCP: files changed and no checkpoint for {minutes} minutes. Save one now with `{} checkpoint --session {sid} ...` (goal, decisions with why, tried, verified, unverified, next), then go on with the task.",
        profile().bridge_cmd()
    ))
}
