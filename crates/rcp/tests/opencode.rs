//! OpenCode adapter: what RCP's plugin sends, and the plugin itself in a stand-in for OpenCode.
//! Both were also run in the real OpenCode 1.19.6 and 2.6.7 on macOS, with a local fake model.

mod common;
use common::*;
use serde_json::{json, Value};
use std::path::Path;

const CHAT: &str = "ses_d3fdb06d7ffeDAW6Y16jLW0P9M";

fn ev(h: &H, name: &str, ws: &Path, extra: Value) -> Value {
    let mut v = json!({"event": name, "session_id": CHAT, "cwd": ws, "agent": "build"});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    h.hook_json(OPENCODE, &v)
}
fn prompt(h: &H, ws: &Path, text: &str, fresh: bool) -> Value {
    ev(h, "prompt", ws, json!({"prompt": text, "fresh": fresh}))
}
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_else(|| panic!("no {k} in {v}"))
}

#[test]
fn rules_come_first_after_a_compaction_and_after_a_restart() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let (m, due) = (marker("RULE"), marker("DUE"));
    h.remember(&pid, &m, json!({}));
    h.commit_to(&pid, &due, json!({"event": "handoff"}));
    let a = prompt(&h, &ws, "fix it", true);
    let p = text(&a, "packet");
    assert!(p.contains(&m) && p.contains("event=\"session.start\"") && p.contains("rcp-opencode") && !p.contains("sandbox"), "{p}");
    assert_eq!((&a["bound"], &a["context"], &a["waiting"]), (&json!(true), &json!(null), &json!(false)));
    let sid = sid_of(p);
    assert_eq!(ev(&h, "step", &ws, json!({})), json!({"bound": true, "waiting": false, "packet": null, "context": null, "followup": null}));

    ev(&h, "compacting", &ws, json!({}));
    let p = ev(&h, "step", &ws, json!({}));
    assert!(text(&p, "packet").contains("event=\"session.compact\"") && text(&p, "packet").contains(&m));
    assert_eq!(ev(&h, "step", &ws, json!({}))["packet"], json!(null), "once");

    // A changed rule is said once, and the whole packet stays as it is.
    let new = marker("NEW");
    h.remember(&pid, &new, json!({}));
    let a = prompt(&h, &ws, "go on", false);
    assert!(text(&a, "context").contains(&new) && a["packet"].is_null(), "{a}");
    assert_eq!(prompt(&h, &ws, "go on", false)["context"], json!(null));
    assert!(text(&prompt(&h, &ws, "\"handoff please\"", false), "context").contains(&due));

    let a = prompt(&h, &ws, "back again", true);
    assert!(text(&a, "packet").contains("event=\"session.resume\"") && text(&a, "packet").contains(&new));
    assert_eq!(h.rcp_session("opencode", CHAT)["id"], sid.as_str());
    assert!(h.kinds(&sid).contains(&"opencode.PreCompact".into()));
}

#[test]
fn an_unbound_folder_gets_nothing_until_it_is_bound() {
    let h = H::new();
    let ws = h.ws("repo");
    let nothing = json!({"bound": false, "waiting": false, "packet": null, "context": null, "followup": null});
    assert_eq!(prompt(&h, &ws, "hi", true), nothing);
    for e in ["step", "compacting", "idle", "error", "tool", "deleted"] {
        assert_eq!(ev(&h, e, &ws, json!({"tool": "bash", "args": {"command": "npm test"}, "ok": true, "can_continue": true})), nothing, "{e}");
    }
    assert!(!h.home.join("journal").exists());
    let pid = h.bind(&ws);
    let m = marker("LATE");
    h.remember(&pid, &m, json!({}));
    assert!(text(&prompt(&h, &ws, "hi again", false), "packet").contains(&m));
}

#[test]
fn a_subagent_gets_its_own_scope_and_identity() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let (main, sub) = (marker("MAIN"), marker("SUB"));
    h.remember(&pid, &main, json!({"audience": "main"}));
    h.remember(&pid, &sub, json!({"audience": "delegated"}));
    let top = sid_of(text(&prompt(&h, &ws, "go", true), "packet"));
    let child = |name: &str, extra: Value| {
        let mut v = json!({"session_id": "ses_child", "parent_id": CHAT, "agent": "general"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        ev(&h, name, &ws, v)
    };
    let a = child("prompt", json!({"prompt": "look around", "fresh": true}));
    let p = text(&a, "packet");
    assert!(p.contains(&sub) && !p.contains(&main), "{p}");
    let sid = sid_of(p);
    assert_ne!(sid, top);
    assert_eq!(h.rcp_session("opencode", "ses_child")["parent_id"], top.as_str());
    child("compacting", json!({}));
    assert!(text(&child("step", json!({})), "packet").contains(&sub), "its own rules again after a compaction");
    // What it edits isn't noted as its parent's work.
    child("tool", json!({"tool": "write", "args": {"files": [ws.join("a.rs")]}, "ok": true}));
    assert!(!h.home.join("journal").exists());
    // OpenCode 2 can still let it go on; OpenCode 1 can't.
    assert!(text(&child("idle", json!({"can_continue": true})), "followup").contains(&sid));
    assert_eq!(child("idle", json!({"can_continue": true}))["followup"], json!(null), "asked once");
    assert!(h.kinds(&top).contains(&"child_finished_without_checkpoint".into()));
}

#[test]
fn it_asks_for_a_checkpoint_once_and_never_after_an_abort() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let sid = sid_of(text(&prompt(&h, &ws, "1", true), "packet"));
    prompt(&h, &ws, "2", false);
    prompt(&h, &ws, "3", false);
    let idle = |go: bool| ev(&h, "idle", &ws, json!({"can_continue": go}))["followup"].clone();
    assert_eq!(idle(false), json!(null), "the user stopped it");
    let ask = idle(true);
    assert!(ask.as_str().unwrap().contains(&sid), "{ask}");
    assert_eq!(idle(true), json!(null));
    let (ok, out) = h.bridge_cmd(OPENCODE, &ws, &["checkpoint", "--session", &sid, "--goal", "from opencode"]);
    assert!(ok, "{out}");
    assert!(h.session_start("claude", &ws, "startup").unwrap().contains("from opencode"));
}

#[test]
fn an_error_is_recorded_and_its_work_recovered() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let sid = sid_of(text(&prompt(&h, &ws, "go", true), "packet"));
    ev(&h, "tool", &ws, json!({"tool": "edit", "args": {"files": [ws.join("src/a.rs")]}, "ok": true}));
    ev(&h, "tool", &ws, json!({"tool": "bash", "args": {"command": "KEY=hunter2 npm test -- --token hunter2"}, "ok": false}));
    ev(&h, "error", &ws, json!({"status": 429}));
    assert!(h.kinds(&sid).contains(&"limit.hit".into()));
    let next = h.session_start("claude", &ws, "startup").unwrap();
    assert!(next.contains("an OpenCode session's log") && next.contains("src/a.rs") && next.contains("`npm test` (failed)"), "{next}");
    assert!(!next.contains("hunter2"));
}

#[test]
fn a_deleted_chat_takes_its_notes_with_it() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    prompt(&h, &ws, "go", true);
    ev(&h, "tool", &ws, json!({"tool": "write", "args": {"files": [ws.join("a.rs")]}, "ok": true}));
    let notes = h.home.join("journal/opencode").join(format!("{CHAT}.jsonl"));
    assert!(notes.exists());
    ev(&h, "deleted", &ws, json!({}));
    assert!(!notes.exists());
    assert!(!h.session_start("claude", &ws, "startup").unwrap().contains("Recovered by RCP"));
}

#[test]
fn an_outage_is_said_once_and_made_up_for() {
    let mut h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let m = marker("RULE");
    h.remember(&pid, &m, json!({}));
    h.stop();
    let a = prompt(&h, &ws, "hi", true);
    assert!(text(&a, "context").contains("NOT restored") && a["waiting"] == true, "{a}");
    assert_eq!(prompt(&h, &ws, "hi", false)["context"], json!(null));
    h.start();
    let a = prompt(&h, &ws, "again", false);
    assert!(text(&a, "packet").contains(&m) && text(&a, "packet").contains("adapter_unavailable"), "{a}");
}

#[test]
fn broken_input_is_answered_quietly() {
    let h = H::new();
    for v in [json!(null), json!({"event": "prompt"}), json!({"session_id": "x"}), json!({"event": "nonsense", "session_id": "x"})] {
        assert_eq!(h.hook_json(OPENCODE, &v)["bound"], json!(false));
    }
}

#[test]
fn a_long_turn_is_asked_for_a_checkpoint_with_a_tool_result() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let sid = sid_of(text(&prompt(&h, &ws, "go", true), "packet"));
    let tool = |extra: Value| {
        let mut v = json!({"tool": "write", "args": {"files": [ws.join("a.rs")]}, "ok": true});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        ev(&h, "tool", &ws, v)["context"].clone()
    };
    let bash = json!({"tool": "bash", "args": {"command": "ls"}});
    assert_eq!(tool(json!({})), json!(null));
    h.minutes_pass("opencode", CHAT, 31);
    let ask = tool(bash.clone());
    let ask = ask.as_str().expect("asked");
    assert!(ask.contains("31 minutes") && ask.contains("rcp-opencode") && ask.contains(&sid), "{ask}");
    assert_eq!(tool(json!({})), json!(null), "once");
    h.now();
    assert!(h.bridge_cmd(OPENCODE, &ws, &["checkpoint", "--session", &sid, "--goal", "g"]).0);
    h.minutes_pass("opencode", CHAT, 31);
    assert_eq!(tool(bash), json!(null), "saved, and nothing changed since");
    // A subagent isn't asked.
    let child = json!({"session_id": "ses_child", "parent_id": CHAT});
    let mut p = child.clone();
    p["prompt"] = json!("look");
    ev(&h, "prompt", &ws, p);
    assert_eq!(tool(child.clone()), json!(null));
    h.minutes_pass("opencode", "ses_child", 60);
    assert_eq!(tool(child), json!(null));
    assert_eq!(h.asked(&sid), 1);
}

/// The plugin, loaded by Node with stand-ins for both versions' APIs. Skipped without Node,
/// except in CI, where it must run.
#[test]
fn the_plugin_works_in_both_versions() {
    if !std::process::Command::new("node").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(std::env::var_os("CI").is_none(), "CI needs Node for this test");
        return;
    }
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.remember(&pid, "RULE-ONE", json!({}));
    let plugin = std::process::Command::new(OPENCODE).arg("settings").env("RCP_HOME", &h.home).output().unwrap().stdout;
    let file = h.dir.join("rcp.mjs");
    std::fs::write(&file, plugin).unwrap();
    let o = std::process::Command::new("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/opencode_plugin.mjs"))
        .args([&file, &ws])
        .env("RCP_HOME", "/nowhere")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let notes = std::fs::read_to_string(h.home.join("journal/opencode/ses_one.jsonl")).unwrap();
    assert!(notes.contains("a.rs") && notes.contains("b.rs") && notes.contains("npm test") && !notes.contains("SECRET"), "{notes}");
}
