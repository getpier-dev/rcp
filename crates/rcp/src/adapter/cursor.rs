//! Cursor's hooks (https://cursor.com/docs/hooks): camelCase events, a flat `hooks.json`,
//! `additional_context` to inject and `followup_message` to go on after a stop.
//!
//! Four things differ from Claude Code and shape this file:
//! * What `sessionStart` returns gets lost when the chat hasn't loaded yet, so the first packet goes in
//!   with the first prompt.
//! * Since 3.36 `beforeSubmitPrompt` can add context. In older versions, and after a compaction, a
//!   packet is queued and goes in with the next tool result.
//! * Nothing runs after a compaction. `preCompact` queues a full packet.
//! * No hook can add context to a subagent. But `preToolUse` may change the call that starts one,
//!   so its packet goes in front of the task it is given. The call's id stands for the subagent,
//!   as `subagentStop` doesn't say which one stopped.
//!
//! `postToolUse` also notes which files and commands a tool touched, for `recover`, and asks for a
//! checkpoint when edits have gone unsaved for long (`remind`).

use super::hook::{self, print, s, Out};
use super::state::{Pending, State, RETRY_MS};
use super::{connect, journal, project_dir, remind};
use crate::client::Client;
use crate::time::Clock;
use serde_json::{json, Value};

pub const EVENTS: [&str; 8] = ["sessionStart", "beforeSubmitPrompt", "preToolUse", "postToolUse", "postToolUseFailure", "preCompact", "stop", "sessionEnd"];

/// The tool that starts a subagent.
const TASK: &str = "Task";

/// `hooks.json`. The stop hook has its own guard against loops, so Cursor's count of five per
/// conversation would only silence later reminders.
pub fn hooks_json(command: &str) -> Value {
    let mut h = serde_json::Map::new();
    for ev in EVENTS {
        let mut one = json!({"command": command, "timeout": 10});
        if ev == "stop" {
            one["loop_limit"] = Value::Null;
        }
        if ev == "preToolUse" {
            one["matcher"] = json!(TASK);
        }
        h.insert(ev.into(), json!([one]));
    }
    json!({"version": 1, "hooks": h})
}

pub fn run(input: &Value) {
    let name = s(input, "hook_event_name").unwrap_or("");
    if name == "preToolUse" {
        print(&before_task(input).map_or(json!({}), |i| json!({"updated_input": i})));
        return;
    }
    // A tool that failed brings its result to the model like any other.
    let event = match name {
        "postToolUseFailure" => "postToolUse",
        e => e,
    };
    let out = s(input, "conversation_id").or_else(|| s(input, "session_id")).map(|id| handle(event, id, input)).unwrap_or_default();
    let text = out.text();
    print(&match event {
        "postToolUse" if text.is_some() => json!({"additional_context": text}),
        "beforeSubmitPrompt" if text.is_some() => json!({"continue": true, "additional_context": text}),
        "stop" if out.block.is_some() => json!({"followup_message": out.block}),
        "beforeSubmitPrompt" => json!({"continue": true}),
        _ => json!({}),
    });
}

/// Whether this Cursor adds what the prompt hook returns to the prompt. Seen in 3.36; older ones
/// may ignore it, so there it waits for a tool result.
fn takes_context_with_prompt(input: &Value) -> bool {
    let mut v = s(input, "cursor_version").unwrap_or("").split('.').map(|n| n.parse::<u32>().unwrap_or(0));
    (v.next().unwrap_or(0), v.next().unwrap_or(0)) >= (3, 36)
}

/// The input of a call that starts a subagent, with the subagent's packet in front of its task.
fn before_task(input: &Value) -> Option<Value> {
    let id = s(input, "conversation_id")?;
    let call = s(input, "tool_use_id")?;
    let task = s(&input["tool_input"], "prompt")?;
    if s(input, "tool_name") != Some(TASK) || !State::open(id).d.greeted {
        return None;
    }
    let mut out = Out::default();
    let child = json!({"session_id": id, "agent_id": call, "agent_type": input["tool_input"]["subagent_type"]});
    hook::step(&mut connect().ok()?, "SubagentStart", &child, &mut out);
    let packet = out.text()?;
    let mut new = input["tool_input"].clone();
    new["prompt"] = json!(format!("{packet}\n\n{task}"));
    Some(new)
}

/// How a finished tool call went, as far as Cursor says.
fn outcome(input: &Value) -> journal::Result {
    if s(input, "hook_event_name") == Some("postToolUseFailure") {
        // Refused or timed out: it may have run in part, or not at all.
        return if s(input, "failure_type").is_none_or(|f| f == "error") { journal::Result::Failed } else { journal::Result::Unclear };
    }
    let out = &input["tool_output"];
    let out = out.as_str().and_then(|t| serde_json::from_str(t).ok()).unwrap_or_else(|| out.clone());
    match ["exitCode", "exit_code"].iter().find_map(|k| out[*k].as_i64()) {
        Some(0) => journal::Result::Worked,
        Some(_) => journal::Result::Failed,
        None if s(input, "tool_name") == Some("Shell") => journal::Result::Unclear,
        None => journal::Result::Worked,
    }
}

fn handle(event: &str, id: &str, input: &Value) -> Out {
    let mut out = Out::default();
    let mut st = State::open(id);
    let now = Clock::System.now_ms();
    let task = event == "postToolUse" && s(input, "tool_name") == Some(TASK) && st.d.greeted;
    if event == "postToolUse" && st.d.greeted {
        let (tool, args, how) = (s(input, "tool_name").unwrap_or(""), &input["tool_input"], outcome(input));
        journal::note(id, tool, args, how);
        if journal::edits(tool, args, how) {
            remind::edited(&mut st.d, now);
            st.save();
        }
    }
    let ask = event == "postToolUse" && remind::due(&st.d, now);
    // Cursor drops what this hook returns when the chat hasn't loaded yet, and RCP is usually faster
    // than that. So it only notes that the chat is new.
    if event == "sessionStart" {
        if !st.d.greeted {
            st.d.queue(Pending::Start);
            st.save();
        }
        return out;
    }
    let with_prompt = event == "beforeSubmitPrompt" && takes_context_with_prompt(input);
    // Most tool calls have nothing to deliver and end here, without asking the runtime.
    if !EVENTS.contains(&event) || (event == "postToolUse" && ((st.d.pending.is_none() && !task && !ask) || (now - st.d.down_at).abs() < RETRY_MS)) {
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
            if st.d.pending == Some(Pending::Start) && !st.d.warned && (with_prompt || event == "postToolUse") {
                st.d.warned = true;
                out.context.push(hook::unavailable(&e));
            }
            st.save();
            return out;
        }
    };
    st.d.down_at = 0;
    st.d.warned = false;
    hook::replay_spool(&mut c);
    // The same fields Claude Code sends, for the shared handler.
    let mut inp = json!({"session_id": id, "cwd": project_dir(&mut c, &roots(input))});
    for k in ["prompt", "trigger", "reason"] {
        inp[k] = input[k].clone();
    }
    match event {
        "beforeSubmitPrompt" => {
            st.d.nudged = false;
            match hook::turn_seen(&mut c, &inp) {
                Ok(Some((_, ev))) => {
                    st.d.queue(match ev {
                        "handoff" => Pending::Handoff,
                        // The chat is older than RCP here, or its folder was bound later.
                        _ if !st.d.greeted && st.d.pending != Some(Pending::Start) => Pending::Resume,
                        _ => Pending::Turn,
                    });
                    st.d.greeted = true;
                }
                // Not in a bound project: there is nothing to show.
                Ok(None) => st.d.pending = None,
                Err(e) => eprintln!("rcp-cursor: {event}: {e}"),
            }
            if with_prompt {
                deliver(&mut c, &mut st, &mut inp, &mut out);
            }
        }
        "postToolUse" => {
            // One left to run in the background isn't done yet, and nothing says when it is.
            if let (true, Some(call), false) = (task, s(input, "tool_use_id"), input["tool_input"]["run_in_background"] == true) {
                let child = json!({"agent_id": call, "agent_type": input["tool_input"]["subagent_type"], "stop_hook_active": true});
                hook::step(&mut c, "SubagentStop", &child, &mut Out::default());
            }
            deliver(&mut c, &mut st, &mut inp, &mut out);
            // One thing at a time: with a packet to read, it can wait for the next tool result.
            if ask && out.context.is_empty() {
                out.context.extend(remind::ask(&mut c, &mut st, &inp, now));
            }
        }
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
        Pending::Start | Pending::Resume | Pending::Compact => {
            inp["source"] = json!(match p {
                Pending::Start => "startup",
                Pending::Compact => "compact",
                _ => "resume",
            });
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
    if out.block.is_some() {
        st.d.asked_at = Clock::System.now_ms();
    }
    out.block = shown.or(out.block.take());
    st.d.nudged = out.block.is_some();
}

fn roots(input: &Value) -> Vec<String> {
    input["workspace_roots"].as_array().into_iter().flatten().filter_map(|r| r.as_str().filter(|r| !r.is_empty()).map(String::from)).collect()
}
