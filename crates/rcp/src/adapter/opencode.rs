//! OpenCode has no hooks file. It loads plugins, so RCP's part inside it is a small one
//! (`opencode/rcp.js`, written by `rcp setup opencode`) that runs `rcp-opencode hook` with a
//! JSON event and does what the answer says. All decisions are made here.
//!
//! The plugin's events: `prompt` (a new message), `step` (before a model call), `tool` (one
//! finished; the answer may ask for a checkpoint), `compacting`, `idle`, `error` and `deleted`. The answer has any of
//!   bound     the session belongs to a bound project; until then the plugin sends little else
//!   waiting   something is still to be shown, so ask again before the next model call
//!   packet    a full packet, which takes the place of an earlier one
//!   context   something to add once: a changed rule, a handoff's commitments, a reminder
//!   followup  go on once more, with this message
//!
//! `fresh` marks the first event of a session since OpenCode started. Like a resumed Claude
//! Code session it gets a full packet, since rules and other agents' work may have moved on.

use super::hook::{self, print, s, Out};
use super::journal;
use super::state::{Pending, State, RETRY_MS};
use super::{connect, exe_and_home, remind};
use crate::time::Clock;
use serde_json::{json, Value};

/// Marks the plugin file as RCP's, so setup never replaces or deletes someone else's.
pub const MARK: &str = "// RCP plugin for OpenCode, written by `rcp setup opencode`.";

/// The plugin, pointed at this binary and data folder.
pub fn plugin() -> String {
    let (exe, home) = exe_and_home();
    include_str!("opencode/rcp.js")
        .replacen("__MARK__", MARK, 1)
        .replacen("\"__BIN__\"", &json!(exe).to_string(), 1)
        .replacen("\"__HOME__\"", &json!(home).to_string(), 1)
}

/// The answer, before it is printed.
#[derive(Default)]
struct Answer {
    bound: bool,
    waiting: bool,
    packet: Option<String>,
    context: Option<String>,
    followup: Option<String>,
}

pub fn run(input: &Value) {
    let a = match (s(input, "event"), s(input, "session_id")) {
        (Some(ev), Some(id)) => handle(ev, id, input),
        _ => Answer::default(),
    };
    print(&json!({"bound": a.bound, "waiting": a.waiting, "packet": a.packet, "context": a.context, "followup": a.followup}));
}

fn handle(event: &str, id: &str, input: &Value) -> Answer {
    let mut a = Answer::default();
    let parent = s(input, "parent_id").filter(|p| *p != id);
    let mut st = State::open(id);
    a.bound = st.d.greeted;
    a.waiting = st.d.pending.is_some();
    let now = Clock::System.now_ms();
    if event == "tool" {
        // A subagent's edits aren't its parent's to report, and its own session isn't recovered.
        if st.d.greeted && parent.is_none() {
            let (tool, args) = (s(input, "tool").unwrap_or(""), &input["args"]);
            let how = match input["ok"].as_bool() {
                Some(true) => journal::Result::Worked,
                Some(false) => journal::Result::Failed,
                None => journal::Result::Unclear,
            };
            journal::note(id, tool, args, how);
            let edit = journal::edits(tool, args, how);
            if edit {
                remind::edited(&mut st.d, now);
            }
            if st.d.pending.is_none() && remind::due(&st.d, now) {
                let session = json!({"session_id": id, "cwd": input["cwd"]});
                match connect() {
                    Ok(mut c) => a.context = remind::ask(&mut c, &mut st, &session, now),
                    Err(_) => {
                        st.d.down_at = now;
                        st.save();
                    }
                }
            } else if edit {
                st.save();
            }
        }
        return a;
    }
    let prompt = event == "prompt";
    if prompt {
        st.d.nudged = false;
        if input["fresh"] == true || !st.d.greeted {
            st.d.queue(Pending::Resume);
        }
    }
    let quiet = match event {
        "prompt" => false,
        // Most model calls bring nothing new and end here, without asking the runtime.
        "step" => st.d.pending.is_none() || (now - st.d.down_at).abs() < RETRY_MS,
        // Never told about RCP, so there is nothing to ask of it or to record.
        _ => !st.d.greeted,
    };
    if quiet {
        return a;
    }
    if event == "deleted" {
        journal::forget(id);
    }
    let cwd = s(input, "cwd");
    let mut c = match connect() {
        Ok(c) => c,
        Err(e) => {
            st.d.down_at = now;
            if event == "compacting" {
                st.d.queue(Pending::Compact);
            }
            if event != "step" {
                hook::spool(&json!({"session_id": parent.unwrap_or(id), "cwd": cwd}), event, &e.to_string());
            }
            // Say it once; the packet stays queued and goes in when the runtime is back.
            if !st.d.warned && (prompt || event == "step") && st.d.pending > Some(Pending::Turn) {
                st.d.warned = true;
                a.context = Some(hook::unavailable(&e));
            }
            a.waiting = st.d.pending.is_some();
            st.save();
            return a;
        }
    };
    st.d.down_at = 0;
    st.d.warned = false;
    hook::replay_spool(&mut c);
    let mut inp = json!({"session_id": id, "cwd": cwd});
    let mut out = Out::default();
    match event {
        "prompt" | "step" => {
            if let Some(p) = st.d.pending {
                let worked = match parent {
                    Some(top) if p != Pending::Compact => {
                        let child = json!({"session_id": top, "agent_id": id, "agent_type": input["agent"]});
                        hook::step(&mut c, "SubagentStart", &child, &mut out)
                    }
                    _ => {
                        let seen = st.d.greeted || input["resumed"] == true;
                        inp["source"] = json!(if p == Pending::Compact { "compact" } else if seen { "resume" } else { "startup" });
                        hook::step(&mut c, "SessionStart", &inp, &mut out)
                    }
                };
                if worked {
                    st.d.greeted = out.bound;
                    st.d.pending = None;
                }
                a.bound = st.d.greeted;
                a.packet = std::mem::take(&mut out).text();
            }
            // A subagent has no prompts of its own user, so it has no turns to count.
            if input["prompt"].is_string() && st.d.greeted && parent.is_none() {
                inp["prompt"] = input["prompt"].clone();
                hook::step(&mut c, "UserPromptSubmit", &inp, &mut out);
                a.context = out.text();
            }
        }
        "compacting" => {
            inp["trigger"] = input["trigger"].clone();
            hook::step(&mut c, "PreCompact", &inp, &mut out);
            st.d.queue(Pending::Compact);
        }
        "idle" => {
            let asked = std::mem::take(&mut st.d.nudged);
            // Only a turn the agent ended itself may be asked to go on.
            inp["stop_hook_active"] = json!(asked || input["can_continue"] != true);
            if parent.is_some() {
                inp["agent_id"] = json!(id);
                inp["agent_type"] = input["agent"].clone();
                hook::step(&mut c, "SubagentStop", &inp, &mut out);
            } else {
                hook::step(&mut c, "Stop", &inp, &mut out);
                if out.block.is_some() {
                    st.d.asked_at = now;
                }
            }
            a.followup = out.block;
            st.d.nudged = a.followup.is_some();
        }
        "error" if parent.is_none() => {
            inp["error"] = json!(match input["status"].as_i64() {
                Some(429) => "rate_limit",
                Some(402) => "billing_error",
                Some(500..=599) => "server_error",
                _ => "error",
            });
            hook::step(&mut c, "StopFailure", &inp, &mut out);
        }
        "deleted" => {
            inp["reason"] = json!("deleted");
            if parent.is_none() {
                hook::step(&mut c, "SessionEnd", &inp, &mut out);
            }
        }
        _ => {}
    }
    a.waiting = st.d.pending.is_some();
    if !st.save() {
        // Without the note that we asked, the next stop would ask again, and again.
        a.followup = None;
    }
    a
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_plugin_is_filled_in() {
        let p = super::plugin();
        assert!(p.starts_with(super::MARK));
        assert!(!p.contains("__BIN__") && !p.contains("__HOME__") && !p.contains("__MARK__"), "{p}");
    }
}
