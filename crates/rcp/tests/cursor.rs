//! Cursor adapter, driven with payloads in the shape Cursor documents (https://cursor.com/docs/hooks).
//! The app (3.36.17) sends every event but `preCompact` and `sessionEnd` in this shape; those two
//! haven't been captured from it.

mod common;
use common::*;
use serde_json::{json, Value};
use std::path::Path;

const CHAT: &str = "668320d2-2fd8-4888-b33c-2a466fec86e7";

fn ev(name: &str, ws: &Path, extra: Value) -> Value {
    let mut v = json!({"conversation_id": CHAT, "generation_id": "g1", "model": "gpt-5", "hook_event_name": name,
        "cursor_version": "3.36.17", "workspace_roots": [ws], "user_email": null, "transcript_path": null});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}
/// A new chat and its first prompt: what the model gets with it.
fn start(h: &H, ws: &Path) -> Option<String> {
    opened(h, ws);
    prompt(h, ws, "hello")
}
fn opened(h: &H, ws: &Path) {
    let r = h.hook_json(CURSOR, &ev("sessionStart", ws, json!({"session_id": CHAT, "is_background_agent": false, "composer_mode": "agent"})));
    assert_eq!(r, json!({}), "Cursor can lose what this hook returns");
}
fn prompt(h: &H, ws: &Path, text: &str) -> Option<String> {
    let r = h.hook_json(CURSOR, &ev("beforeSubmitPrompt", ws, json!({"prompt": text, "attachments": []})));
    assert_eq!(r["continue"], true, "a prompt is never held back");
    r["additional_context"].as_str().map(String::from)
}
fn tool(h: &H, ws: &Path) -> Option<String> {
    let r = h.hook_json(CURSOR, &ev("postToolUse", ws, json!({"tool_name": "Shell", "tool_input": {"command": "ls"}, "tool_output": "{}", "tool_use_id": "t", "cwd": "", "duration": 5})));
    r["additional_context"].as_str().map(String::from)
}
fn stop(h: &H, ws: &Path, status: &str) -> Option<String> {
    let r = h.hook_json(CURSOR, &ev("stop", ws, json!({"status": status, "loop_count": 0})));
    r["followup_message"].as_str().map(String::from)
}

#[test]
fn rules_come_at_the_start_and_again_after_a_compaction() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let m = marker("CURSOR-RULE");
    h.remember(&pid, &m, json!({}));
    let first = start(&h, &ws).expect("packet");
    let first = first.as_str();
    assert!(first.contains(&m) && first.contains("event=\"session.start\"") && first.contains("rcp-cursor") && first.contains("sandbox"), "{first}");
    assert!(first.ends_with("</rcp-memory>"));
    let sid = sid_of(first);
    assert_eq!(tool(&h, &ws), None, "once");
    assert_eq!(prompt(&h, &ws, "fix the bug"), None, "nothing changed, nothing added");
    opened(&h, &ws);
    assert_eq!(tool(&h, &ws), None, "a start that comes late changes nothing");
    assert_eq!(h.hook_json(CURSOR, &ev("preCompact", &ws, json!({"trigger": "auto", "context_usage_percent": 85}))), json!({}));
    let after = tool(&h, &ws).expect("packet with the first tool result after the compaction");
    assert!(after.contains(&m) && after.contains("event=\"session.compact\""), "{after}");
    assert_eq!(sid_of(&after), sid);
    assert_eq!(tool(&h, &ws), None, "once");
    assert_eq!(h.rcp_session("cursor", CHAT)["id"], sid.as_str());
    let k = h.kinds(&sid);
    assert!(k.contains(&"cursor.SessionStart".into()) && k.contains(&"cursor.PreCompact".into()), "{k:?}");
}

#[test]
fn a_failed_tool_brings_the_packet_too() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let m = marker("RULE");
    h.remember(&pid, &m, json!({}));
    start(&h, &ws);
    h.hook_json(CURSOR, &ev("preCompact", &ws, json!({"trigger": "auto"})));
    let failed = json!({"tool_name": "Shell", "tool_input": {}, "tool_use_id": "t", "cwd": "", "error_message": "exit 1", "failure_type": "error", "duration": 5, "is_interrupt": false});
    let r = h.hook_json(CURSOR, &ev("postToolUseFailure", &ws, failed));
    assert!(r["additional_context"].as_str().expect("packet").contains(&m));
    assert_eq!(tool(&h, &ws), None, "once");
}

#[test]
fn a_changed_rule_and_a_handoff_arrive_with_the_prompt() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.remember(&pid, "old", json!({}));
    let due = marker("DUE");
    h.commit_to(&pid, &due, json!({"event": "handoff"}));
    start(&h, &ws);
    let new = marker("NEW-RULE");
    h.remember(&pid, &new, json!({}));
    let t = prompt(&h, &ws, "go on").expect("delta");
    assert!(t.contains(&new) && !t.contains(&due));
    assert!(prompt(&h, &ws, "handoff please").unwrap().contains(&due));
    assert_eq!(tool(&h, &ws), None, "once");
}

#[test]
fn an_older_cursor_gets_everything_with_the_next_tool_result() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let old = |name: &str, extra: Value| {
        let mut v = ev(name, &ws, extra);
        v["cursor_version"] = json!("3.32.0");
        h.hook_json(CURSOR, &v)
    };
    let say = |text: &str| assert_eq!(old("beforeSubmitPrompt", json!({"prompt": text})), json!({"continue": true}));
    let tool = || old("postToolUse", json!({"tool_name": "Shell", "tool_input": {}, "tool_use_id": "t"}))["additional_context"].as_str().map(String::from);
    let (m, due, new) = (marker("RULE"), marker("DUE"), marker("NEW-RULE"));
    h.remember(&pid, &m, json!({}));
    h.commit_to(&pid, &due, json!({"event": "handoff"}));
    assert_eq!(old("sessionStart", json!({"session_id": CHAT})), json!({}));
    say("hi");
    let t = tool().expect("packet");
    assert!(t.contains(&m) && t.contains("event=\"session.start\""), "{t}");
    assert_eq!(tool(), None, "once");
    h.remember(&pid, &new, json!({}));
    say("go on");
    let t = tool().expect("delta");
    assert!(t.contains(&new) && !t.contains(&due));
    say("handoff please");
    assert!(tool().unwrap().contains(&due));
    // Without a tool call there is still the stop.
    say("/handoff");
    let stop = || old("stop", json!({"status": "completed", "loop_count": 0}))["followup_message"].as_str().map(String::from);
    assert!(stop().expect("follow-up").contains(&due));
    assert_eq!(stop(), None);
}

#[test]
fn a_chat_older_than_its_binding_is_caught_up() {
    let h = H::new();
    let ws = h.ws("repo");
    assert_eq!(start(&h, &ws), None, "unbound: nothing is injected");
    assert_eq!(tool(&h, &ws), None);
    let pid = h.bind(&ws);
    let m = marker("LATE");
    h.remember(&pid, &m, json!({}));
    assert_eq!(tool(&h, &ws), None, "only from the next prompt on");
    let t = prompt(&h, &ws, "hi again").expect("full packet");
    assert!(t.contains(&m) && t.contains("event=\"session.resume\""), "{t}");
}

#[test]
fn stop_asks_for_a_checkpoint_once_and_never_after_an_abort() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let sid = sid_of(&start(&h, &ws).unwrap());
    for i in 0..2 {
        assert_eq!(stop(&h, &ws, "completed"), None);
        prompt(&h, &ws, &format!("step {i}"));
    }
    assert_eq!(stop(&h, &ws, "aborted"), None, "the user stopped it");
    let ask = stop(&h, &ws, "completed").expect("asked");
    assert!(ask.contains("rcp-cursor") && ask.contains(&sid), "{ask}");
    assert_eq!(stop(&h, &ws, "completed"), None, "not twice in a row");
    let (ok, out) = h.bridge_cmd(CURSOR, &ws, &["checkpoint", "--session", &sid, "--goal", "from cursor"]);
    assert!(ok, "{out}");
    assert_eq!(stop(&h, &ws, "completed"), None);
    // The next agent, in another app, continues from it.
    assert!(h.session_start("claude", &ws, "startup").unwrap().contains("from cursor"));
    assert_eq!(stop(&h, &ws, "error"), None);
    assert!(h.kinds(&sid).contains(&"turn_failed".into()));
}

#[test]
fn an_outage_is_said_and_made_up_for() {
    let mut h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let m = marker("RULE");
    h.remember(&pid, &m, json!({}));
    h.stop();
    assert!(start(&h, &ws).unwrap().contains("NOT restored"));
    assert_eq!(prompt(&h, &ws, "hi"), None, "said once");
    assert_eq!(tool(&h, &ws), None);
    h.start();
    let t = prompt(&h, &ws, "again").unwrap();
    assert!(t.contains(&m) && t.contains("adapter_unavailable"), "{t}");
}

#[test]
fn parallel_tool_calls_deliver_a_packet_once() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.remember(&pid, "r", json!({}));
    start(&h, &ws);
    h.hook_json(CURSOR, &ev("preCompact", &ws, json!({"trigger": "auto"})));
    let n = std::thread::scope(|s| {
        let t: Vec<_> = (0..8).map(|_| s.spawn(|| tool(&h, &ws).is_some())).collect();
        t.into_iter().map(|t| t.join().unwrap()).filter(|x| *x).count()
    });
    assert_eq!(n, 1);
}

#[test]
fn several_folders_open_never_guess_a_project() {
    let h = H::new();
    let (a, b, c) = (h.ws("a"), h.ws("b"), h.ws("c"));
    let at = |roots: Value, id: &str| h.hook_json(CURSOR, &json!({"hook_event_name": "beforeSubmitPrompt", "conversation_id": id, "cursor_version": "3.36.17", "workspace_roots": roots, "prompt": "hi"}));
    h.bind(&b);
    assert!(at(json!([a, b]), "one")["additional_context"].is_string(), "the only bound folder");
    h.bind(&c);
    assert_eq!(at(json!([a, b, c]), "two"), json!({"continue": true}), "two projects: no guess");
    assert!(at(json!([c, b]), "three")["additional_context"].is_string(), "the first folder is the main one");
}

#[test]
fn claude_hooks_that_cursor_also_runs_stay_out_of_it() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    // Cursor loads ~/.claude/settings.json, under its own or Claude's event names.
    for name in ["sessionStart", "SessionStart"] {
        assert_eq!(h.hook_raw(HOOK, &ev(name, &ws, json!({"session_id": CHAT, "source": "startup"})), &[]), "");
    }
    assert!(h.rcp_session("claude-code", CHAT).is_null());
}

#[test]
fn unknown_or_broken_input_is_answered_quietly() {
    let h = H::new();
    // Cursor's terminal app reads the same file but sends other field names.
    for v in [json!({"hookEventName": "Stop", "sessionId": "x"}), json!(null), json!({"hook_event_name": "workspaceOpen", "conversation_id": "x"})] {
        assert_eq!(h.hook_json(CURSOR, &v), json!({}));
    }
}

#[test]
fn a_subagent_starts_with_its_packet_in_front_of_its_task() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let (main, sub) = (marker("MAIN"), marker("SUB"));
    h.remember(&pid, &main, json!({"audience": "main"}));
    h.remember(&pid, &sub, json!({"audience": "delegated"}));
    let input = json!({"description": "look", "prompt": "find the bug", "subagent_type": "explore", "model": "fast"});
    let call = |name: &str, tool: &str, extra: Value| {
        let mut v = json!({"tool_name": tool, "tool_input": input, "tool_use_id": "call-1\nfc_1", "cwd": ""});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        h.hook_json(CURSOR, &ev(name, &ws, v))
    };
    assert_eq!(call("preToolUse", "Task", json!({})), json!({}), "before RCP greeted the chat");
    let top = sid_of(&start(&h, &ws).unwrap());
    let r = call("preToolUse", "Task", json!({}));
    let new = &r["updated_input"];
    let p = new["prompt"].as_str().expect("a changed task");
    assert!(p.contains(&sub) && !p.contains(&main) && p.ends_with("find the bug"), "{p}");
    assert_eq!((&new["subagent_type"], &new["model"], &new["description"]), (&input["subagent_type"], &input["model"], &input["description"]));
    assert_eq!(r.as_object().unwrap().len(), 1, "it says nothing about permission");
    assert_ne!(sid_of(p), top);
    assert_eq!(call("preToolUse", "Shell", json!({})), json!({}));
    assert_eq!(call("postToolUse", "Task", json!({"tool_output": "{}"})), json!({}));
    assert!(h.kinds(&top).contains(&"child_finished_without_checkpoint".into()), "{:?}", h.kinds(&top));
}

#[test]
fn unsaved_work_is_found_from_what_the_tools_did() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let done = |name: &str, tool: &str, input: Value, extra: Value| {
        let mut v = json!({"tool_name": tool, "tool_input": input, "tool_use_id": "t", "cwd": ""});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        h.hook_json(CURSOR, &ev(name, &ws, v))
    };
    let write = |f: &str| json!({"file_path": ws.join(f), "content": "hunter2"});
    done("postToolUse", "Write", write("early.rs"), json!({"tool_output": "{}"}));
    assert!(!h.home.join("journal").exists(), "nothing before RCP greeted the chat");
    start(&h, &ws);
    prompt(&h, &ws, "go");
    done("postToolUse", "Write", write("src/a.rs"), json!({"tool_output": "{}"}));
    done("postToolUse", "Grep", write("src/read.rs"), json!({"tool_output": "{\"success\":true}"}));
    done("postToolUseFailure", "Write", write("src/no.rs"), json!({"failure_type": "error", "error_message": "hunter2"}));
    done("postToolUse", "Shell", json!({"command": "TOKEN=hunter2 cargo test --token hunter2"}), json!({"tool_output": "{\"exitCode\":1,\"stdout\":\"hunter2\"}"}));
    stop(&h, &ws, "error");
    let next = h.session_start("claude", &ws, "startup").unwrap();
    assert!(next.contains("a Cursor session's log") && next.contains("src/a.rs") && !next.contains("src/no.rs") && !next.contains("src/read.rs"), "{next}");
    assert!(next.contains("`cargo test` (failed)") && !next.contains("hunter2"), "{next}");
    let notes = std::fs::read_to_string(h.home.join(format!("journal/cursor/{CHAT}.jsonl"))).unwrap();
    assert!(!notes.contains("hunter2"), "{notes}");
}

#[test]
fn a_long_turn_is_asked_for_a_checkpoint_with_a_tool_result() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let sid = sid_of(&start(&h, &ws).unwrap());
    let write = || {
        let v = json!({"tool_name": "Write", "tool_input": {"file_path": ws.join("a.rs")}, "tool_output": "{}", "tool_use_id": "t"});
        h.hook_json(CURSOR, &ev("postToolUse", &ws, v))["additional_context"].as_str().map(String::from)
    };
    assert_eq!(write(), None);
    h.minutes_pass("cursor", CHAT, 31);
    // A packet that waits comes first, alone.
    h.hook_json(CURSOR, &ev("preCompact", &ws, json!({"trigger": "auto"})));
    let packet = tool(&h, &ws).unwrap();
    assert!(packet.contains("session.compact") && !packet.contains("no checkpoint for"), "{packet}");
    let ask = tool(&h, &ws).expect("asked");
    assert!(ask.contains("31 minutes") && ask.contains("rcp-cursor") && ask.contains(&sid), "{ask}");
    assert_eq!(write(), None, "once");
    h.now();
    assert!(h.bridge_cmd(CURSOR, &ws, &["checkpoint", "--session", &sid, "--goal", "g"]).0);
    h.minutes_pass("cursor", CHAT, 31);
    assert_eq!(tool(&h, &ws), None, "saved, and nothing changed since");
    assert_eq!(h.asked(&sid), 1);
}
