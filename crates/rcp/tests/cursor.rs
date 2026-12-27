//! Cursor adapter, driven with payloads in the shape Cursor documents
//! (https://cursor.com/docs/hooks). Not yet captured from a live Cursor.

mod common;
use common::*;
use serde_json::{json, Value};
use std::path::Path;

const CHAT: &str = "668320d2-2fd8-4888-b33c-2a466fec86e7";

fn ev(name: &str, ws: &Path, extra: Value) -> Value {
    let mut v = json!({"conversation_id": CHAT, "generation_id": "g1", "model": "gpt-5", "hook_event_name": name,
        "cursor_version": "3.32.0", "workspace_roots": [ws], "user_email": null, "transcript_path": null});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}
fn start(h: &H, ws: &Path) -> Value {
    h.hook_json(CURSOR, &ev("sessionStart", ws, json!({"session_id": CHAT, "is_background_agent": false, "composer_mode": "agent"})))
}
fn prompt(h: &H, ws: &Path, text: &str) {
    let r = h.hook_json(CURSOR, &ev("beforeSubmitPrompt", ws, json!({"prompt": text, "attachments": []})));
    assert_eq!(r, json!({"continue": true}), "a prompt is never held back");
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
    let r = start(&h, &ws);
    let first = r["additional_context"].as_str().expect("packet");
    assert!(first.contains(&m) && first.contains("rcp-cursor") && first.contains("sandbox"), "{first}");
    assert!(first.ends_with("</rcp-memory>"));
    let sid = sid_of(first);
    prompt(&h, &ws, "fix the bug");
    assert_eq!(tool(&h, &ws), None, "nothing changed, nothing added");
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
fn a_changed_rule_and_a_handoff_arrive_with_the_next_tool_result() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.remember(&pid, "old", json!({}));
    let due = marker("DUE");
    h.commit_to(&pid, &due, json!({"event": "handoff"}));
    start(&h, &ws);
    let new = marker("NEW-RULE");
    h.remember(&pid, &new, json!({}));
    prompt(&h, &ws, "go on");
    let t = tool(&h, &ws).expect("delta");
    assert!(t.contains(&new) && !t.contains(&due));
    prompt(&h, &ws, "handoff please");
    assert!(tool(&h, &ws).unwrap().contains(&due));
    // Without a tool call there is still the stop.
    prompt(&h, &ws, "/handoff");
    assert!(stop(&h, &ws, "completed").expect("follow-up").contains(&due));
    assert_eq!(stop(&h, &ws, "completed"), None);
}

#[test]
fn a_chat_older_than_its_binding_is_caught_up() {
    let h = H::new();
    let ws = h.ws("repo");
    assert_eq!(start(&h, &ws), json!({}), "unbound: nothing is injected");
    prompt(&h, &ws, "hi");
    assert_eq!(tool(&h, &ws), None);
    let pid = h.bind(&ws);
    let m = marker("LATE");
    h.remember(&pid, &m, json!({}));
    assert_eq!(tool(&h, &ws), None, "only from the next prompt on");
    prompt(&h, &ws, "hi again");
    let t = tool(&h, &ws).expect("full packet");
    assert!(t.contains(&m) && t.contains("event=\"session.resume\""), "{t}");
}

#[test]
fn stop_asks_for_a_checkpoint_once_and_never_after_an_abort() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let sid = sid_of(start(&h, &ws)["additional_context"].as_str().unwrap());
    for i in 0..3 {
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
    assert!(start(&h, &ws)["additional_context"].as_str().unwrap().contains("NOT restored"));
    prompt(&h, &ws, "hi");
    assert_eq!(tool(&h, &ws), None);
    h.start();
    prompt(&h, &ws, "again");
    let t = tool(&h, &ws).unwrap();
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
    let at = |roots: Value, id: &str| h.hook_json(CURSOR, &json!({"hook_event_name": "sessionStart", "conversation_id": id, "cursor_version": "3", "workspace_roots": roots}));
    h.bind(&b);
    assert!(at(json!([a, b]), "one")["additional_context"].is_string(), "the only bound folder");
    h.bind(&c);
    assert_eq!(at(json!([a, b, c]), "two"), json!({}), "two projects: no guess");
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
