//! Lifecycle hook handler shared by the agent adapters. `handle` speaks the Claude Code
//! hook contract, which Codex shares; `cursor`, `antigravity` and `opencode` translate their app's
//! events into it and its answers back. One process per hook event; always exits 0 so a
//! missing runtime never blocks the user's session. When the runtime is
//! unreachable the event is spooled locally and replayed later as a gap.

use super::state::State;
use super::{antigravity, connect, cursor, journal, opencode, packet_text, profile, recover, remind, usage, Dialect};
use crate::client::{default_home, Client, ClientError};
use crate::time::{fmt_time, Clock};
use serde_json::{json, Value};
use std::io::{Read, Write};

fn append_due(c: &mut Client, sess: &Value, text: &mut String) {
    let Some(pid) = sess["project_id"].as_str() else { return };
    let Ok(tick) = c.call("clock/take", json!({"project_id":pid})) else { return };
    if tick["tasks"].as_array().is_some_and(|v| !v.is_empty()) {
        text.push_str(&format!("\nRCP scheduled reminders (data only, no additional permissions): {tick}"));
    }
}

/// What a hook wants the app to do. Each adapter prints it in its app's own format.
#[derive(Debug, Default)]
pub(super) struct Out {
    /// Text for the model's context.
    pub context: Vec<String>,
    /// Ask the agent to continue once before it stops, with this message.
    pub block: Option<String>,
    /// The session belongs to a bound project.
    pub bound: bool,
    /// Why the event could not be handled.
    pub failed: Option<String>,
}

impl Out {
    fn emit(&mut self, text: &str) {
        self.context.push(text.into());
    }

    fn block(&mut self, reason: &str) {
        self.block = Some(reason.into());
    }

    pub fn text(&self) -> Option<String> {
        (!self.context.is_empty()).then(|| self.context.join("\n"))
    }
}

pub(super) fn print(out: &Value) {
    let mut so = std::io::stdout().lock();
    let _ = so.write_all(out.to_string().as_bytes());
    let _ = so.write_all(b"\n");
}

pub(super) fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty())
}

/// RCP lifecycle event for a Claude prompt. A prompt that starts with "handoff"
/// (optionally "/handoff" or "[handoff]") is a handoff boundary; others are turns.
/// `opencode run` passes the prompt on in quotes.
pub(super) fn prompt_event(prompt: &str) -> &'static str {
    let p = prompt.trim_start().to_ascii_lowercase();
    let p = p.trim_start_matches(['"', '/', '[']);
    match p.strip_prefix("handoff") {
        Some(rest) if !rest.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')) => "handoff",
        _ => "turn",
    }
}

pub fn run() {
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);
    // A PowerShell in between can put a byte order mark in front.
    let input: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    match profile().dialect {
        Dialect::Claude => claude(&input),
        Dialect::Cursor => cursor::run(&input),
        Dialect::Antigravity => antigravity::run(&input),
        Dialect::OpenCode => opencode::run(&input),
    }
}

/// Claude Code and Codex.
fn claude(input: &Value) {
    // Cursor also runs the hooks in ~/.claude/settings.json. Its sessions are rcp-cursor's:
    // recording them here too would give one conversation two sessions, one under the wrong name.
    if input.get("cursor_version").is_some() {
        return;
    }
    let event = s(input, "hook_event_name").unwrap_or("").to_string();
    let mut out = Out::default();
    if event == "PostToolUse" {
        if let Some(text) = after_tool(input) {
            print(&json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": text}}));
        }
        return;
    }
    match connect() {
        Ok(mut c) => {
            replay_spool(&mut c);
            step(&mut c, &event, input, &mut out);
            keep_time(&event, input, &out);
            // It answered but couldn't restore anything. These apps never ask again.
            if let (true, "SessionStart" | "SubagentStart", Some(e)) = (out.context.is_empty(), event.as_str(), out.failed.take()) {
                out.emit(&unavailable(&e));
            }
        }
        Err(e) => {
            spool(input, &event, &e.to_string());
            if event == "SessionStart" || event == "SubagentStart" {
                out.emit(&unavailable(&e));
            }
        }
    }
    if let Some(text) = out.text() {
        print(&json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": text}}));
    }
    if let Some(reason) = &out.block {
        print(&json!({"decision": "block", "reason": reason}));
    }
}

/// What `after_tool` has to know later: that the session is in a bound project, and when it was last asked.
fn keep_time(event: &str, input: &Value, out: &Out) {
    let Some(id) = s(input, "session_id") else { return };
    match event {
        "SessionStart" | "UserPromptSubmit" if out.bound => {
            let mut st = State::open(id);
            if !st.d.greeted {
                st.d.greeted = true;
                st.save();
            }
        }
        "Stop" if out.block.is_some() => {
            if let Some(mut st) = State::existing(id) {
                st.d.asked_at = Clock::System.now_ms();
                st.save();
            }
        }
        _ => {}
    }
}

/// A tool finished: note an edit, and ask for a checkpoint if work has gone unsaved for long.
fn after_tool(input: &Value) -> Option<String> {
    // A subagent is asked when it stops, and its edits aren't its parent's to report.
    if s(input, "agent_id").is_some() {
        return None;
    }
    let mut st = State::existing(s(input, "session_id")?).filter(|st| st.d.greeted)?;
    let now = Clock::System.now_ms();
    // Claude Code only runs this hook after a tool that worked. Codex starts a patch's result with its exit code.
    let failed = s(input, "tool_response").and_then(|r| r.strip_prefix("Exit code: ")).is_some_and(|r| !r.starts_with("0\n"));
    let how = if failed { journal::Result::Failed } else { journal::Result::Worked };
    let edit = journal::edits(s(input, "tool_name").unwrap_or(""), &input["tool_input"], how);
    if edit {
        remind::edited(&mut st.d, now);
    }
    if remind::due(&st.d, now) {
        match connect() {
            Ok(mut c) => return remind::ask(&mut c, &mut st, input, now),
            Err(_) => st.d.down_at = now,
        }
    } else if !edit {
        return None;
    }
    st.save();
    None
}

/// Handle one event, reporting an error on stderr. Returns whether it worked.
pub(super) fn step(c: &mut Client, event: &str, input: &Value, out: &mut Out) -> bool {
    match handle(c, event, input, out) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("{}: {event}: {e}", profile().bin);
            out.failed = Some(e.to_string());
            false
        }
    }
}

pub(super) fn unavailable(e: &dyn std::fmt::Display) -> String {
    format!(
        "<rcp-memory status=\"unavailable\">RCP could not restore its memory at {} ({e}). Standing instructions, commitments and checkpoints were NOT restored. Do not assume there are none; tell the user if it matters.</rcp-memory>",
        fmt_time(Clock::System.now_ms())
    )
}

pub(super) type Res = Result<(), Box<dyn std::error::Error>>;

pub(super) fn session_for(c: &mut Client, input: &Value) -> Result<Option<Value>, Box<dyn std::error::Error>> {
    let Some(ext) = s(input, "session_id") else { return Ok(None) };
    let r = c.call("sessions/register", json!({"client": profile().client, "external_id": ext, "cwd": s(input, "cwd")}))?;
    Ok(Some(r["session"].clone()))
}

pub(super) fn record(c: &mut Client, session_id: Option<&str>, kind: &str, gap: bool, detail: Value) {
    let _ = c.call("events/record", json!({"session_id": session_id, "client": profile().client, "kind": kind, "gap": gap, "detail": detail}));
}

/// Warn threshold in percent (`RCP_<CLI>_LIMIT_WARN`, default 85; 0 disables warnings).
fn warn_at() -> f64 {
    profile().env("LIMIT_WARN").and_then(|v| v.parse().ok()).unwrap_or(85.0)
}

/// Usage high enough that unsaved work is at risk, or None. Records a CLI-reported
/// limit hit (Codex `rate_limit_reached_type`) once per limit window.
fn usage_check(c: &mut Client, sid: &str, input: &Value) -> Option<usage::Usage> {
    let u = usage::for_hook(profile().client, input, Clock::System.now_ms())?;
    if let Some(kind) = &u.reached {
        let ext = s(input, "session_id").unwrap_or("");
        let key = format!("{kind}|{:?}", u.windows.iter().map(|w| w.resets_at).collect::<Vec<_>>());
        let marker = default_home().join("usage").join(profile().client).join(format!("{}.hit", ext.replace(['/', '.'], "_")));
        if std::fs::read_to_string(&marker).ok().as_deref() != Some(key.as_str()) {
            let _ = std::fs::create_dir_all(marker.parent().unwrap());
            let _ = std::fs::write(&marker, &key);
            let summary = format!(
                "{} reported a usage limit reached ({kind}; {}). A turn may have stopped before it finished; anything not checkpointed is unrecorded.",
                profile().label, u.describe()
            );
            record(c, Some(sid), "limit.hit", true, json!({"summary": summary, "error": kind, "usage": u.to_json(), "observed_by": "rollout"}));
        }
    }
    let w = warn_at();
    let high = u.reached.is_some() || (w > 0.0 && u.highest().is_some_and(|x| x.used_percent >= w));
    high.then_some(u)
}

fn usage_state(u: &usage::Usage) -> String {
    match &u.reached {
        Some(k) => format!("A usage limit has been reached ({k}; {}).", u.describe()),
        None => format!("Usage limits are nearly used up: {}.", u.describe()),
    }
}

fn usage_line(u: &usage::Usage, sid: &str) -> String {
    let state = usage_state(u);
    format!(
        "<rcp-usage>{state} A limit can stop this session mid-task, and the next agent will only know what was checkpointed. \
         Before any other work, save a checkpoint now (`{} checkpoint --session {sid} ...` with goal, decisions with why, tried, verified, unverified, next); \
         it is sent to Pier at once, so your other agents can continue. This comes first: if the limit cuts the session short, the sync must already be done. \
         Keep checkpointing after each finished step until the limit resets.</rcp-usage>",
        profile().bridge_cmd()
    )
}

fn turns_since_checkpoint(c: &mut Client, sid: &str) -> i64 {
    turns_since(c, sid, "checkpoint").unwrap_or(0)
}

fn turns_since(c: &mut Client, sid: &str, what: &str) -> Option<i64> {
    c.call("sessions/get", json!({"session_id": sid})).ok()?["session"][format!("turns_since_{what}")].as_i64()
}

// A timed-out call can still send its reply. Never read that reply as the
// result of the next local request, and never replay a possibly completed write.
fn best_effort_sync(c: &mut Client, method: &str, project_id: &str) -> Res {
    if c.call(method, json!({"project_id": project_id})).is_err() {
        *c = connect()?;
    }
    Ok(())
}

/// Record the user's prompt as a turn. None if the session isn't bound.
pub(super) fn turn_seen(c: &mut Client, input: &Value) -> Result<Option<(Value, &'static str)>, Box<dyn std::error::Error>> {
    let Some(sess) = session_for(c, input)?.filter(|x| x["bound"].as_bool().unwrap_or(false)) else { return Ok(None) };
    let ev = prompt_event(s(input, "prompt").unwrap_or(""));
    let mut d = json!({"event": ev});
    if let Some(log) = recover::log_of(input) {
        d["log"] = json!(log);
    }
    record(c, sess["id"].as_str(), "turn", false, d);
    Ok(Some((sess, ev)))
}

/// What the model should see with this prompt: everything on a handoff, otherwise only changes.
pub(super) fn turn_packet(c: &mut Client, sess: &Value, ev: &str, input: &Value, out: &mut Out) -> Res {
    let sid = sess["id"].as_str().unwrap_or("");
    let mut text = String::new();
    if !(ev == "turn" && profile().env("TURN_DELTA").as_deref() == Some("0")) {
        // Ordinary turns only get a packet when the applicable rules changed.
        let mode = if ev == "turn" { "delta" } else { "full" };
        let r = c.call("context/recall", json!({"session_id": sid, "event": ev, "record_presentation": true, "mode": mode}))?;
        if !r["unchanged"].as_bool().unwrap_or(false) {
            text = packet_text(&r["packet"]);
        }
    }
    if let Some(u) = usage_check(c, sid, input) {
        record(c, Some(sid), "usage.warning", false, json!({"usage": u.to_json()}));
        // Near a limit, deliver anything still queued before the turn starts.
        if let Some(pid) = sess["project_id"].as_str() {
            best_effort_sync(c, "sync/flush", pid)?;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&usage_line(&u, sid));
    }
    append_due(c, sess, &mut text);
    if !text.is_empty() {
        out.emit(&text);
    }
    Ok(())
}

fn handle(c: &mut Client, event: &str, input: &Value, out: &mut Out) -> Res {
    match event {
        "SessionStart" => {
            let Some(ext) = s(input, "session_id") else { return Ok(()) };
            let source = s(input, "source").unwrap_or("startup");
            let mut params = json!({"client": profile().client, "external_id": ext, "cwd": s(input, "cwd")});
            if source == "startup" {
                if let Ok(r) = std::env::var("RCP_HANDOFF_REF") {
                    params["handoff_ref"] = json!(r);
                }
            }
            let reg = c.call("sessions/register", params)?;
            let sess = &reg["session"];
            let sid = sess["id"].as_str().unwrap_or("");
            if !sess["bound"].as_bool().unwrap_or(false) {
                return Ok(()); // no explicit binding or lineage: inject nothing
            }
            out.bound = true;
            record(c, Some(sid), &profile().kind("SessionStart"), false, json!({"source": source}));
            // Demo isolation knob: e.g. RCP_CLAUDE_SILENT_SOURCES=resume (RCP_CODEX_… for Codex) proves a marker
            // reached the model through the compact packet and not the resume packet.
            if profile().env("SILENT_SOURCES").ok_or(()).is_ok_and(|v| v.split(',').any(|x| x.trim() == source)) {
                return Ok(());
            }
            let ev = match source {
                "resume" => "session.resume",
                "compact" => "session.compact",
                "clear" => "session.clear",
                _ => "session.start",
            };
            // Projects with Pier sync on: refresh Pier's shared state first, so work done on another
            // machine shows up. Best effort; a slow or absent Pier never blocks the session.
            if let Some(pid) = sess["project_id"].as_str() {
                // Work another session never saved, so this one can pick it up.
                if source != "compact" && recover::others(c, sid, pid) {
                    best_effort_sync(c, "sync/flush", pid)?;
                }
                best_effort_sync(c, "sync/pull", pid)?;
            }
            let r = c.call("context/recall", json!({"session_id": sid, "event": ev, "record_presentation": true}))?;
            let mut text = packet_text(&r["packet"]);
            if let Some(u) = usage_check(c, sid, input) {
                text.push('\n');
                text.push_str(&usage_line(&u, sid));
            }
            append_due(c, sess, &mut text);
            out.emit(&text);
        }
        "UserPromptSubmit" => {
            if let Some((sess, ev)) = turn_seen(c, input)? {
                out.bound = true;
                turn_packet(c, &sess, ev, input, out)?;
            }
        }
        "SubagentStart" => {
            let parent_ext = s(input, "session_id");
            let agent_id = s(input, "agent_id");
            let (Some(parent_ext), Some(agent_id)) = (parent_ext, agent_id) else {
                record(c, None, "subagent_without_lineage", true, json!({"detail": "SubagentStart without session_id/agent_id; child left unlinked"}));
                return Ok(());
            };
            let parent = c.call("sessions/lookup", json!({"client": profile().client, "external_id": parent_ext}))?;
            let Some(pid) = parent["session"]["id"].as_str().map(String::from) else {
                // Parent never registered (adapter missing at its start): we cannot establish lineage.
                return Ok(());
            };
            if !parent["session"]["bound"].as_bool().unwrap_or(false) {
                return Ok(());
            }
            let child = c.call(
                "sessions/linkChild",
                json!({"parent_session_id": pid, "client": profile().client, "external_id": agent_id,
                       "agent_type": s(input, "agent_type"), "lineage_source": format!("{}:SubagentStart", profile().client)}),
            )?;
            let cid = child["session"]["id"].as_str().unwrap_or("").to_string();
            record(c, Some(&cid), &profile().kind("SubagentStart"), false, json!({"agent_type": s(input, "agent_type")}));
            let r = c.call("context/recall", json!({"session_id": cid, "event": "subagent.start", "record_presentation": true}))?;
            out.bound = true;
            out.emit(&packet_text(&r["packet"]));
        }
        "SubagentStop" => {
            let Some(agent_id) = s(input, "agent_id") else { return Ok(()) };
            let child = c.call("sessions/lookup", json!({"client": profile().client, "external_id": agent_id}))?;
            let Some(cid) = child["session"]["id"].as_str().map(String::from) else { return Ok(()) };
            if !child["session"]["bound"].as_bool().unwrap_or(false) {
                return Ok(());
            }
            // Observed fact only. We never parse the child's final message into decisions.
            record(c, Some(&cid), &profile().kind("SubagentStop"), false, json!({"agent_type": s(input, "agent_type")}));
            let g = c.call("sessions/get", json!({"session_id": cid}))?;
            if g["session"]["checkpoint_count"].as_i64() == Some(0) {
                let already_nudged = input.get("stop_hook_active").and_then(Value::as_bool).unwrap_or(false);
                if !already_nudged && profile().env("CHILD_NUDGE").as_deref() != Some("0") {
                    // Ask once, at the moment it matters, instead of the user prompting for it.
                    record(c, Some(&cid), "nudge.checkpoint", false, json!({"at": "SubagentStop"}));
                    out.block(&format!(
                        "RCP: before you finish, record what you did under your own RCP session id {cid}: run `{} checkpoint --session {cid} --goal \"...\" --decision \"...\" --why \"...\" --verified \"...\" --unverified \"...\" --next \"...\"` (omit what you do not know), then finish.",
                        profile().bridge_cmd()
                    ));
                    return Ok(());
                }
                let parent = g["session"]["parent_id"].as_str().map(String::from);
                record(c, parent.as_deref(), "child_finished_without_checkpoint", true,
                    json!(format!("delegated session {cid} ({}) stopped without recording a checkpoint; its decisions and reasons are unknown", s(input, "agent_type").unwrap_or("?"))));
            }
        }
        "PreCompact" | "PostCompact" | "SessionEnd" => {
            let Some(sess) = session_for(c, input)? else { return Ok(()) };
            if sess["bound"].as_bool().unwrap_or(false) {
                out.bound = true;
                let mut d = json!({});
                for k in ["trigger", "reason"] {
                    if let Some(v) = s(input, k) {
                        d[k] = json!(v);
                    }
                }
                if let Some(sum) = s(input, "compact_summary") {
                    d["compact_summary_chars"] = json!(sum.len());
                }
                record(c, sess["id"].as_str(), &profile().kind(event), false, d);
                if let ("SessionEnd", Some(sid), Some(pid)) = (event, sess["id"].as_str(), sess["project_id"].as_str()) {
                    if recover::own(c, sid, input, recover::Why::Ended) {
                        best_effort_sync(c, "sync/flush", pid)?;
                    }
                }
            }
        }
        "Stop" => {
            // Opportunistic: deliver pending checkpoints if this project opted in to a sink.
            let Some(sess) = session_for(c, input)? else { return Ok(()) };
            let Some(pid) = sess["project_id"].as_str() else { return Ok(()) };
            best_effort_sync(c, "sync/flush", pid)?;
            let every: i64 = profile().env("NUDGE_TURNS").and_then(|v| v.parse().ok()).unwrap_or(3);
            let active = input.get("stop_hook_active").and_then(Value::as_bool).unwrap_or(false);
            let sid = sess["id"].as_str().unwrap_or("").to_string();
            let sid = sid.as_str();
            if !active && sess["bound"].as_bool().unwrap_or(false) {
                // Near a usage limit, any unsaved turn is at risk: nudge regardless of NUDGE_TURNS.
                if let Some(u) = usage_check(c, sid, input) {
                    let turns = turns_since_checkpoint(c, sid);
                    if turns > 0 {
                        record(c, Some(sid), "nudge.checkpoint", false, json!({"at": "Stop", "reason": "usage", "usage": u.to_json(), "turns_since_checkpoint": turns}));
                        out.block(&format!(
                            "RCP: {} {turns} turn(s) since the last checkpoint. Highest priority, before anything else: save one now with `{} checkpoint --session {sid} ...` with what you actually know. It syncs to Pier immediately, so no work from this session is lost if the limit stops it.",
                            usage_state(&u),
                            profile().bridge_cmd()
                        ));
                        return Ok(());
                    }
                }
            }
            if every > 0 && !active {
                let turns = turns_since_checkpoint(c, sid);
                // The model may have said that nothing changed; asking after every reply costs a reply each.
                if turns >= every && turns_since(c, sid, "nudge").is_none_or(|n| n >= every) {
                    record(c, Some(sid), "nudge.checkpoint", false, json!({"at": "Stop", "turns_since_checkpoint": turns}));
                    out.block(&format!(
                        "RCP: {turns} turns since this session last saved a checkpoint. If the work state changed, run `{} checkpoint --session {sid} ...` with what you actually know (goal, decisions with why, tried with why ruled out, verified, unverified, next); if nothing changed, just stop.",
                        profile().bridge_cmd()
                    ));
                }
            }
        }
        // Claude Code: the turn ended on an API error instead of Stop. Output is ignored; record it.
        "StopFailure" => {
            let Some(sess) = session_for(c, input)? else { return Ok(()) };
            if !sess["bound"].as_bool().unwrap_or(false) {
                return Ok(());
            }
            let sid = sess["id"].as_str().unwrap_or("");
            let err = s(input, "error").unwrap_or("unknown");
            let limit = matches!(err, "rate_limit" | "billing_error");
            let turns = turns_since_checkpoint(c, sid);
            let u = usage::for_hook(profile().client, input, Clock::System.now_ms());
            let found = recover::own(c, sid, input, recover::Why::Failed(err));
            let mut summary = format!(
                "a {} turn ended on `{err}`{} with {turns} turn(s) since the last checkpoint; {}, so check the working tree before continuing.",
                profile().label,
                s(input, "error_details").map(|d| format!(" ({})", d.chars().take(120).collect::<String>())).unwrap_or_default(),
                if found { "the files and commands were recovered from its log, the reasons were not" } else { "what was not checkpointed is unrecorded" }
            );
            if let Some(u) = &u {
                summary.push_str(&format!(" Usage: {}.", u.describe()));
            }
            record(c, Some(sid), if limit { "limit.hit" } else { "turn_failed" }, true, json!({
                "summary": summary, "error": err, "error_details": s(input, "error_details"),
                "turns_since_checkpoint": turns, "recovered": found, "usage": u.map(|u| u.to_json()), "observed_by": "StopFailure",
            }));
            // A limit stopped the turn: still deliver whatever is queued for Pier.
            if let Some(pid) = sess["project_id"].as_str() {
                best_effort_sync(c, "sync/flush", pid)?;
            }
        }
        "Notification" => {
            let t = s(input, "notification_type").unwrap_or("");
            if t.starts_with("quota_") {
                if let Some(sess) = session_for(c, input)?.filter(|x| x["bound"].as_bool().unwrap_or(false)) {
                    record(c, sess["id"].as_str(), &profile().kind("Notification"), false, json!({"notification_type": t, "message": s(input, "message")}));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn spool(input: &Value, event: &str, err: &str) {
    let dir = default_home().join("spool").join(profile().client);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let now = Clock::System.now_ms();
    let rec = json!({"occurred_at": fmt_time(now), "hook_event_name": event, "external_session_id": s(input, "session_id"),
                     "agent_id": s(input, "agent_id"), "cwd": s(input, "cwd"), "error": err});
    let name = format!("{now}-{}.json", crate::ids::new_id("ev"));
    let _ = std::fs::write(dir.join(name), rec.to_string());
}

const SPOOL_MAX: usize = 50;

/// Turn spooled "adapter could not reach the runtime" records into gap events.
pub(super) fn replay_spool(c: &mut Client) {
    let dir = default_home().join("spool").join(profile().client);
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let mut files: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    files.sort();
    // A long outage says the same thing many times over; the newest are enough.
    let old = files.len().saturating_sub(SPOOL_MAX);
    for f in files.drain(..old) {
        let _ = std::fs::remove_file(&f);
    }
    for f in files {
        let Ok(txt) = std::fs::read_to_string(&f) else { continue };
        // Whoever removes it reports it: hooks run in parallel, and each outage counts once.
        if std::fs::remove_file(&f).is_err() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(&txt) else { continue };
        let mut sid = None;
        if let Some(ext) = rec["external_session_id"].as_str() {
            if let Ok(r) = c.call("sessions/register", json!({"client": profile().client, "external_id": ext, "cwd": rec["cwd"]})) {
                sid = r["session"]["id"].as_str().map(String::from);
            }
        }
        let mut p = json!({"client": profile().client, "kind": "adapter_unavailable", "gap": true, "occurred_at": rec["occurred_at"],
                           "detail": format!("runtime unreachable during {}; nothing was restored or recorded for that event", rec["hook_event_name"].as_str().unwrap_or("?"))});
        if sid.is_some() {
            p["session_id"] = json!(sid);
        } else if let Some(cwd) = rec["cwd"].as_str() {
            if let Ok(r) = c.call("projects/resolve", json!({"path": cwd})) {
                p["project_id"] = r["project"]["id"].clone();
            }
        }
        // Gone again: keep it for next time. A record the runtime refuses would never go through.
        if let Err(ClientError::Io(_)) = c.call("events/record", p) {
            let _ = std::fs::write(&f, txt);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn handoff_detection() {
        assert_eq!(super::prompt_event("handoff: wrap up"), "handoff");
        assert_eq!(super::prompt_event("  /handoff"), "handoff");
        assert_eq!(super::prompt_event("[HANDOFF] now"), "handoff");
        assert_eq!(super::prompt_event("\"handoff please\""), "handoff");
        assert_eq!(super::prompt_event("please fix the handoff code"), "turn");
        assert_eq!(super::prompt_event("handoff_test.rs fails"), "turn");
        assert_eq!(super::prompt_event("handoffs are slow, why?"), "turn");
        assert_eq!(super::prompt_event("handoff"), "handoff");
    }
}
