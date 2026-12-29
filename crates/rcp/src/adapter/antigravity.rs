//! Antigravity's hooks (https://antigravity.google/docs/hooks): named groups in `hooks.json`,
//! camelCase fields, `injectSteps` to add context and `decision: continue` to go on after a stop.
//! The app, its CLI and its IDE share the format and the global file.
//!
//! `PreInvocation` runs before every model call, and that one hook is enough to restore. There is no event
//! for a prompt or a compaction, but the conversation's log, whose path every hook gets, has an
//! entry for each (`USER_INPUT`, `CHECKPOINT`). RCP reads only what was added since the last
//! call and only the entries' types. Injected steps stay in the conversation, so a packet goes
//! in once per occasion, never on every call.
//!
//! `PostToolUse` can't add context. It only notes which files and commands a tool touched, for
//! `recover`. When edits have gone unsaved for long, the `PreInvocation` that follows asks (`remind`).

use super::hook::{self, print, s, Out};
use super::state::{Pending, State, RETRY_MS};
use super::{connect, journal, project_dir, remind};
use crate::ids::fnv64;
use crate::time::Clock;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Seek, SeekFrom};

pub const EVENTS: [&str; 3] = ["PreInvocation", "PostToolUse", "Stop"];
/// Our group in `hooks.json`.
pub const GROUP: &str = "rcp";

pub fn hooks_json(command: &str) -> Value {
    let one = json!([{"type": "command", "command": command, "timeout": 10}]);
    // Tool events group their hooks by the tools they are for.
    json!({GROUP: {"PreInvocation": one, "PostToolUse": [{"matcher": "*", "hooks": one}], "Stop": one}})
}

pub fn run(input: &Value) {
    let Some(id) = s(input, "conversationId") else {
        print(&json!({}));
        return;
    };
    if s(input, "hookEventName") == Some("PostToolUse") {
        after_tool(id, input);
        print(&json!({}));
        return;
    }
    // Versions before `hookEventName` existed: only Stop says why it stopped.
    let stop = s(input, "hookEventName").map_or(input.get("terminationReason").is_some(), |e| e == "Stop");
    if stop {
        print(&match on_stop(id, input).block {
            Some(reason) => json!({"decision": "continue", "reason": reason}),
            None => json!({"decision": "stop"}),
        });
    } else {
        print(&match before_model(id, input).text() {
            Some(text) => json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]}),
            None => json!({}),
        });
    }
}

/// What the log gained since it was last read.
#[derive(Debug, Default, PartialEq)]
struct News {
    prompts: usize,
    compactions: usize,
    replies: usize,
    /// Where to read from next time.
    offset: u64,
}

/// Read the log from `offset`. None if there is no log to read.
fn read_log(path: &str, offset: u64) -> Option<News> {
    let mut f = std::fs::File::open(path).ok()?;
    // A shorter file was rewritten, for example after the user undid a turn: only its end is new.
    let offset = offset.min(f.metadata().ok()?.len());
    f.seek(SeekFrom::Start(offset)).ok()?;
    let mut n = News { offset, ..News::default() };
    let mut r = BufReader::new(f);
    let mut line = Vec::new();
    loop {
        line.clear();
        let len = r.read_until(b'\n', &mut line).ok()?;
        if len == 0 || line.last() != Some(&b'\n') {
            return Some(n); // the end, or a line still being written
        }
        n.offset += len as u64;
        #[derive(serde::Deserialize)]
        struct Entry<'a> {
            #[serde(rename = "type", borrow)]
            kind: Option<std::borrow::Cow<'a, str>>,
        }
        match serde_json::from_slice::<Entry>(&line).ok().and_then(|e| e.kind).as_deref() {
            Some("USER_INPUT") => n.prompts += 1,
            Some("CHECKPOINT") => n.compactions += 1,
            Some("PLANNER_RESPONSE") => n.replies += 1,
            _ => {}
        }
    }
}

/// A subagent's top-level conversation.
fn root<'a>(id: &str, input: &'a Value) -> Option<&'a str> {
    s(input, "rootConversationId").filter(|r| *r != id)
}

fn dirs(input: &Value) -> Vec<String> {
    let more = input["workspacePaths"].as_array().into_iter().flatten().filter_map(Value::as_str);
    s(input, "cwd").into_iter().chain(more).filter(|p| !p.is_empty()).map(String::from).collect()
}

/// Note what a tool changed, in case the session stops before it saves.
fn after_tool(id: &str, input: &Value) {
    // A subagent's work isn't its parent's to report.
    if root(id, input).is_some() {
        return;
    }
    let mut st = State::open(id);
    if !st.d.greeted {
        return;
    }
    let call = &input["toolCall"];
    let (tool, args, how) = (s(call, "name").unwrap_or(""), &call["args"], outcome(input));
    journal::note(id, tool, args, how);
    if journal::edits(tool, args, how) {
        remind::edited(&mut st.d, Clock::System.now_ms());
        st.save();
    }
}

/// `error` stays empty when a command fails. Only the first words of its result say so.
fn outcome(input: &Value) -> journal::Result {
    if s(input, "error").is_some() {
        return journal::Result::Failed;
    }
    if s(&input["toolCall"], "name") != Some("run_command") {
        return journal::Result::Worked;
    }
    match exit_code(s(input, "result").unwrap_or("")) {
        Some(0) => journal::Result::Worked,
        Some(_) => journal::Result::Failed,
        // Still running, or never allowed to run.
        None => journal::Result::Unclear,
    }
}

fn exit_code(result: &str) -> Option<i64> {
    let n = result.lines().next()?.strip_prefix("Command exited with code ")?;
    n.trim_end().trim_end_matches('.').parse().ok()
}

fn before_model(id: &str, input: &Value) -> Out {
    let mut out = Out::default();
    let mut st = State::open(id);
    let now = Clock::System.now_ms();
    let first = st.d.prompt.is_none();
    let prompt = s(input, "lastUserInput").unwrap_or("");
    let hash = fnv64(prompt.as_bytes());
    let log = s(input, "transcriptPath").and_then(|p| {
        // A shorter transcript may already contain a replacement prompt.
        let changed = st.d.prompt.is_some_and(|last| last != hash);
        let rewind = changed && std::fs::metadata(p).is_ok_and(|m| m.len() < st.d.offset);
        read_log(p, if rewind { 0 } else { st.d.offset })
    });
    let new_prompt = first || st.d.prompt != Some(hash) || log.as_ref().is_some_and(|n| n.prompts > 0);
    if !first && log.as_ref().is_some_and(|n| n.compactions > 0) && st.d.greeted {
        st.d.queue(Pending::Compact);
    }
    let replies = log.as_ref().is_some_and(|n| n.replies > 0);
    if let Some(n) = &log {
        st.d.offset = n.offset;
    }
    st.d.prompt = Some(hash);
    if new_prompt {
        st.d.nudged = false;
        if !st.d.greeted {
            // Its first packet, or its folder wasn't bound yet when it last asked.
            st.d.queue(Pending::Resume);
        }
    }
    // In the middle of a turn: a new prompt or a packet comes first.
    let ask = !new_prompt && st.d.pending.is_none() && root(id, input).is_none() && remind::due(&st.d, now);
    // Most model calls bring nothing new and end here, without asking the runtime.
    if (!new_prompt && st.d.pending.is_none() && !ask) || (!new_prompt && (now - st.d.down_at).abs() < RETRY_MS) {
        st.save();
        return out;
    }
    let mut c = match connect() {
        Ok(c) => c,
        Err(e) => {
            st.d.down_at = now;
            if new_prompt {
                hook::spool(&json!({"session_id": root(id, input).unwrap_or(id), "cwd": dirs(input).first()}), "PreInvocation", &e.to_string());
            }
            // Say it once; the packet stays queued and goes in when the runtime is back.
            if !st.d.warned && st.d.pending > Some(Pending::Turn) {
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
    let mut inp = json!({"session_id": id, "cwd": project_dir(&mut c, &dirs(input)), "prompt": prompt});
    match (st.d.pending, root(id, input)) {
        (Some(_), Some(top)) if !st.d.greeted => {
            let child = json!({"session_id": top, "agent_id": id});
            if hook::step(&mut c, "SubagentStart", &child, &mut out) {
                st.d.greeted = out.bound;
                st.d.pending = None;
            }
        }
        (Some(p), _) => {
            inp["source"] = json!(match p {
                Pending::Compact => "compact",
                _ if replies || !first => "resume",
                _ => "startup",
            });
            if hook::step(&mut c, "SessionStart", &inp, &mut out) {
                st.d.greeted = out.bound;
                st.d.pending = None;
            }
        }
        (None, _) => {}
    }
    // A subagent has no prompts of its own user, so it has no turns to count.
    if new_prompt && st.d.greeted && root(id, input).is_none() {
        hook::step(&mut c, "UserPromptSubmit", &inp, &mut out);
    }
    if ask {
        out.context.extend(remind::ask(&mut c, &mut st, &inp, now));
    }
    st.save();
    out
}

fn on_stop(id: &str, input: &Value) -> Out {
    let mut out = Out::default();
    let mut st = State::open(id);
    let asked = std::mem::take(&mut st.d.nudged);
    // Never told about RCP, so there is nothing to ask of it.
    if !st.d.greeted {
        return out;
    }
    let Ok(mut c) = connect() else {
        hook::spool(&json!({"session_id": root(id, input).unwrap_or(id), "cwd": dirs(input).first()}), "Stop", "runtime unreachable");
        st.save();
        return out;
    };
    let mut inp = json!({"session_id": id});
    let why = s(input, "terminationReason").unwrap_or("");
    let again = asked || input["continuationActive"] == true || input["executionNum"].as_i64().unwrap_or(0) > 0;
    // Only a turn the agent ended itself, with nothing left running, may be asked to go on.
    let done = matches!(why, "" | "NO_TOOL_CALL") && input["fullyIdle"] != false;
    inp["stop_hook_active"] = json!(again || !done);
    if root(id, input).is_some() {
        if done {
            inp["agent_id"] = json!(id);
            hook::step(&mut c, "SubagentStop", &inp, &mut out);
        }
    } else if why == "ERROR" {
        inp["error"] = json!("error");
        inp["error_details"] = input["error"].clone();
        hook::step(&mut c, "StopFailure", &inp, &mut out);
    } else {
        hook::step(&mut c, "Stop", &inp, &mut out);
        if out.block.is_some() {
            st.d.asked_at = Clock::System.now_ms();
        }
    }
    st.d.nudged = out.block.is_some();
    if !st.save() {
        out.block = None;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commands_exit_code_is_in_the_first_line_of_its_result() {
        assert_eq!(exit_code("Command exited with code 254.\n\nCommand output:\nnpm error"), Some(254));
        assert_eq!(exit_code("Command exited with code 0."), Some(0));
        assert_eq!(exit_code("Command is running in the background\nCommand exited with code 1."), None);
        assert_eq!(exit_code(""), None);
    }

    #[test]
    fn the_log_is_read_once_and_only_whole_lines() {
        let f = std::env::temp_dir().join(crate::ids::new_id("aglog"));
        let p = f.to_str().unwrap();
        let a = "{\"step_index\":0,\"type\":\"USER_INPUT\"}\n{\"type\":\"PLANNER_RESPONSE\",\"content\":\"CHECKPOINT\"}\n";
        std::fs::write(&f, format!("{a}{{\"type\":\"CHECK")).unwrap();
        let n = read_log(p, 0).unwrap();
        assert_eq!(n, News { prompts: 1, compactions: 0, replies: 1, offset: a.len() as u64 });
        let b = "{\"type\":\"CHECKPOINT\"}\nnot json\n";
        std::fs::write(&f, format!("{a}{b}")).unwrap();
        let n = read_log(p, n.offset).unwrap();
        assert_eq!((n.prompts, n.compactions), (0, 1));
        assert_eq!(read_log(p, n.offset).unwrap().compactions, 0, "read once");
        std::fs::write(&f, a).unwrap();
        assert_eq!(read_log(p, n.offset).unwrap(), News { offset: a.len() as u64, ..News::default() }, "a shorter log brings nothing new");
        std::fs::remove_file(&f).unwrap();
        assert!(read_log(p, 0).is_none());
    }
}
