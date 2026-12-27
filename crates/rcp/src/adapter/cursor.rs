//! Cursor's hooks (https://cursor.com/docs/hooks): camelCase events, a flat `hooks.json`,
//! `additional_context` to inject and `followup_message` to go on after a stop.
//!
//! Three things differ from Claude Code and shape this file:
//! * Only `sessionStart`, `postToolUse` and `postToolUseFailure` can add context. `beforeSubmitPrompt` can't, so what
//!   a prompt or a compaction calls for is queued and goes in with the next tool result.
//! * Nothing runs after a compaction. `preCompact` queues a full packet.
//! * Hooks can't reach into a subagent, and `subagentStop` doesn't say which one stopped.
//!   Subagents therefore get no session of their own.

use super::hook::{self, print, s, Out};
use super::state::{Pending, State};
use super::{connect, project_dir};
use crate::client::Client;
use crate::time::Clock;
use serde_json::{json, Value};

pub const EVENTS: [&str; 7] = ["sessionStart", "beforeSubmitPrompt", "postToolUse", "postToolUseFailure", "preCompact", "stop", "sessionEnd"];

/// After the runtime failed to answer, tool calls don't try again for this long.
const RETRY_MS: i64 = 30_000;

/// `hooks.json`. The stop hook has its own guard against loops, so Cursor's count of five per
/// conversation would only silence later reminders.
pub fn hooks_json(command: &str) -> Value {
    let mut h = serde_json::Map::new();
    for ev in EVENTS {
        let mut one = json!({"command": command, "timeout": 10});
        if ev == "stop" {
            one["loop_limit"] = Value::Null;
        }
        h.insert(ev.into(), json!([one]));
    }
    json!({"version": 1, "hooks": h})
}

pub fn run(input: &Value) {
    // A tool that failed brings its result to the model like any other.
    let event = match s(input, "hook_event_name").unwrap_or("") {
        "postToolUseFailure" => "postToolUse",
        e => e,
    };
    let out = s(input, "conversation_id").or_else(|| s(input, "session_id")).map(|id| handle(event, id, input)).unwrap_or_default();
    let text = out.text();
    print(&match event {
        "sessionStart" | "postToolUse" if text.is_some() => json!({"additional_context": text}),
        "stop" if out.block.is_some() => json!({"followup_message": out.block}),
        "beforeSubmitPrompt" => json!({"continue": true}),
        _ => json!({}),
    });
}

fn handle(event: &str, id: &str, input: &Value) -> Out {
    let mut out = Out::default();
    let mut st = State::open(id);
    let now = Clock::System.now_ms();
    // Most tool calls have nothing to deliver and end here, without asking the runtime.
    if !EVENTS.contains(&event) || (event == "postToolUse" && (st.d.pending.is_none() || (now - st.d.down_at).abs() < RETRY_MS)) {
        return out;
    }
    let mut c = match connect() {
        Ok(c) => c,
        Err(e) => {
            st.d.down_at = now;
            match event {
                "postToolUse" => {}
                "preCompact" if st.d.greeted => st.d.queue(Pending::Compact),
                _ => {}
            }
            if event != "postToolUse" {
                hook::spool(&json!({"session_id": id, "cwd": roots(input).first()}), event, &e.to_string());
            }
            if event == "sessionStart" {
                out.context.push(hook::unavailable(&e));
            }
            st.save();
            return out;
        }
    };
    st.d.down_at = 0;
    hook::replay_spool(&mut c);
    // The same fields Claude Code sends, for the shared handler.
    let mut inp = json!({"session_id": id, "cwd": project_dir(&mut c, &roots(input))});
    for k in ["prompt", "trigger", "reason"] {
        inp[k] = input[k].clone();
    }
    match event {
        "sessionStart" => {
            inp["source"] = json!("startup");
            if hook::step(&mut c, "SessionStart", &inp, &mut out) && out.bound {
                st.d.greeted = true;
                st.d.pending = None;
            }
        }
        "beforeSubmitPrompt" => {
            st.d.nudged = false;
            match hook::turn_seen(&mut c, &inp) {
                Ok(Some((_, "handoff"))) => st.d.queue(Pending::Handoff),
                // The chat is older than RCP here, or its folder was bound later.
                Ok(Some(_)) if !st.d.greeted => st.d.queue(Pending::Resume),
                Ok(Some(_)) => st.d.queue(Pending::Turn),
                Ok(None) => {}
                Err(e) => eprintln!("rcp-cursor: {event}: {e}"),
            }
        }
        "postToolUse" => deliver(&mut c, &mut st, &mut inp, &mut out),
        "preCompact" => {
            if hook::step(&mut c, "PreCompact", &inp, &mut out) && out.bound {
                st.d.queue(Pending::Compact);
            }
        }
        "stop" => stop(&mut c, &mut st, &mut inp, input, &mut out),
        "sessionEnd" => {
            hook::step(&mut c, "SessionEnd", &inp, &mut out);
        }
        _ => {}
    }
    if !st.save() {
        // Without the note that we asked, the next stop would ask again, and again.
        out.block = None;
    }
    out
}

/// Give the model the packet that was waiting for a hook that can add context.
fn deliver(c: &mut Client, st: &mut State, inp: &mut Value, out: &mut Out) {
    let Some(p) = st.d.pending else { return };
    let ok = match p {
        Pending::Turn | Pending::Handoff => {
            let ev = if p == Pending::Handoff { "handoff" } else { "turn" };
            match hook::session_for(c, inp) {
                Ok(Some(sess)) if sess["bound"].as_bool().unwrap_or(false) => match hook::turn_packet(c, &sess, ev, inp, out) {
                    Ok(()) => true,
                    Err(e) => {
                        eprintln!("rcp-cursor: {ev}: {e}");
                        false
                    }
                },
                Ok(_) => true,
                Err(_) => false,
            }
        }
        Pending::Resume | Pending::Compact => {
            inp["source"] = json!(if p == Pending::Compact { "compact" } else { "resume" });
            hook::step(c, "SessionStart", inp, out)
        }
    };
    if ok {
        st.d.pending = None;
        st.d.greeted |= !out.context.is_empty() && p != Pending::Turn;
    }
}

fn stop(c: &mut Client, st: &mut State, inp: &mut Value, input: &Value, out: &mut Out) {
    let asked = std::mem::take(&mut st.d.nudged);
    match s(input, "status") {
        Some("error") => {
            inp["error"] = json!("error");
            hook::step(c, "StopFailure", inp, out);
            return;
        }
        // The user stopped it: deliver what is saved, but don't start the agent again.
        Some("aborted") => inp["stop_hook_active"] = json!(true),
        _ => inp["stop_hook_active"] = json!(asked),
    }
    let may_ask = inp["stop_hook_active"] == false;
    // A handoff that used no tool: what is due hasn't been shown yet, so this is the last chance.
    if may_ask && st.d.pending == Some(Pending::Handoff) {
        deliver(c, st, inp, out);
        if let Some(text) = out.text() {
            out.block = Some(format!("RCP: before you finish this handoff, read what is due and act on it.\n{text}"));
        }
        inp["stop_hook_active"] = json!(true);
    }
    let shown = out.block.take();
    hook::step(c, "Stop", inp, out);
    out.block = shown.or(out.block.take());
    st.d.nudged = out.block.is_some();
}

fn roots(input: &Value) -> Vec<String> {
    input["workspace_roots"].as_array().into_iter().flatten().filter_map(|r| r.as_str().filter(|r| !r.is_empty()).map(String::from)).collect()
}
