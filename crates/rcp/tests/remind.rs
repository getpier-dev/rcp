//! The reminder to save in the middle of a long turn, in Claude Code. The other apps' tests are in their own files.

mod common;
use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const CHAT: &str = "0b7f7c1e-long-turn";

fn tool(h: &H, ws: &Path, name: &str, extra: Value) -> Option<String> {
    tool_env(h, ws, name, extra, &[])
}
fn tool_env(h: &H, ws: &Path, name: &str, extra: Value, env: &[(&str, &str)]) -> Option<String> {
    let mut v = json!({"hook_event_name": "PostToolUse", "session_id": CHAT, "cwd": ws, "tool_name": name,
        "tool_input": {"file_path": ws.join("a.rs"), "command": "ls"}, "tool_response": {}, "tool_use_id": "t"});
    v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    h.hook_env(v, env)
}
fn edit(h: &H, ws: &Path) -> Option<String> {
    tool(h, ws, "Edit", json!({}))
}
fn save(h: &H, ws: &Path, sid: &str, goal: &str) {
    h.now();
    let (ok, out) = h.bridge_cmd(HOOK, ws, &["checkpoint", "--session", sid, "--goal", goal]);
    assert!(ok, "{out}");
}
fn open(h: &H) -> (PathBuf, String) {
    let ws = h.ws("repo");
    h.bind(&ws);
    let sid = sid_of(&h.session_start(CHAT, &ws, "startup").unwrap());
    h.prompt(CHAT, &ws, "a long task");
    (ws, sid)
}

#[test]
fn it_asks_once_per_interval_while_edits_are_unsaved() {
    let h = H::new();
    let (ws, sid) = open(&h);
    assert_eq!(edit(&h, &ws), None);
    h.minutes_pass("claude-code", CHAT, 29);
    assert_eq!(edit(&h, &ws), None, "not yet");
    h.minutes_pass("claude-code", CHAT, 2);
    let ask = tool(&h, &ws, "Bash", json!({})).expect("asked with any tool's result");
    assert!(ask.contains("31 minutes") && ask.contains("rcp-claude") && ask.contains(&format!("checkpoint --session {sid}")), "{ask}");
    assert!(ask.len() < 400, "short: {ask}");
    assert_eq!(edit(&h, &ws), None, "once");
    h.minutes_pass("claude-code", CHAT, 29);
    assert_eq!(edit(&h, &ws), None);
    h.minutes_pass("claude-code", CHAT, 2);
    assert!(edit(&h, &ws).unwrap().contains("62 minutes"), "still not saved");
    assert_eq!(h.asked(&sid), 2);
}

#[test]
fn a_save_starts_the_time_again() {
    let h = H::new();
    let (ws, sid) = open(&h);
    edit(&h, &ws);
    h.minutes_pass("claude-code", CHAT, 31);
    save(&h, &ws, &sid, "first");
    assert_eq!(tool(&h, &ws, "Bash", json!({})), None, "saved by itself, just in time");
    h.minutes_pass("claude-code", CHAT, 60);
    assert_eq!(tool(&h, &ws, "Bash", json!({})), None, "nothing changed since");
    assert_eq!(edit(&h, &ws), None, "the next edit starts it");
    assert_eq!(h.asked(&sid), 0);
}

#[test]
fn edits_count_from_first_edit_after_save() {
    let h = H::new();
    let (ws, sid) = open(&h);
    edit(&h, &ws);
    h.minutes_pass("claude-code", CHAT, 50);
    let ago = |m: i64| h.set_time(&rcp_core::time::fmt_time(rcp_core::time::Clock::System.now_ms() - m * 60_000));
    ago(20);
    assert!(h.bridge_cmd(HOOK, &ws, &["checkpoint", "--session", &sid, "--goal", "one"]).0);
    assert_eq!(edit(&h, &ws), None, "saved 20 minutes ago");
    ago(35);
    assert!(h.bridge_cmd(HOOK, &ws, &["checkpoint", "--session", &sid, "--goal", "two"]).0);
    h.minutes_pass("claude-code", CHAT, 15);
    ago(0);
    assert_eq!(edit(&h, &ws), None, "only 15 minutes of edits");
    h.minutes_pass("claude-code", CHAT, 16);
    assert!(edit(&h, &ws).unwrap().contains("31 minutes"));
}

#[test]
fn the_hook_is_only_for_edits_and_commands() {
    let settings = |bin: &str| String::from_utf8(std::process::Command::new(bin).arg("settings").output().unwrap().stdout).unwrap();
    let c: Value = serde_json::from_str(&settings(HOOK)).unwrap();
    let on = &c["hooks"]["PostToolUse"][0];
    assert_eq!(on["matcher"], "Edit|Write|NotebookEdit|Bash|PowerShell");
    assert_eq!(on["hooks"], c["hooks"]["Stop"][0]["hooks"]);
    assert!(c["hooks"]["Stop"][0].get("matcher").is_none());
    let text = settings(CODEX);
    let x: Value = serde_json::Deserializer::from_str(&text[text.find('{').unwrap()..]).into_iter().next().unwrap().unwrap();
    let on = &x["hooks"]["PostToolUse"][0];
    assert_eq!(on["matcher"], "apply_patch|Bash");
    assert_eq!(on["hooks"], x["hooks"]["Stop"][0]["hooks"]);
    assert!(cfg!(windows) || text.contains("-c 'hooks.PostToolUse=[{matcher=\"apply_patch|Bash\",hooks="), "{text}");
}

#[test]
fn edits_after_an_old_save_are_asked_for() {
    let h = H::new();
    let (ws, sid) = open(&h);
    // Saved in 2026-12-01, by the runtime's clock.
    let (ok, _) = h.bridge_cmd(HOOK, &ws, &["checkpoint", "--session", &sid, "--goal", "old"]);
    assert!(ok);
    assert_eq!(edit(&h, &ws), None, "an old save alone is no reason, the first edit has only just been made");
    h.minutes_pass("claude-code", CHAT, 31);
    assert!(edit(&h, &ws).unwrap().contains("31 minutes"));
}

#[test]
fn reading_and_running_things_is_never_a_reason() {
    let h = H::new();
    let (ws, sid) = open(&h);
    for t in ["Bash", "Read", "mcp__x__edit"] {
        assert_eq!(tool(&h, &ws, t, json!({})), None);
    }
    h.minutes_pass("claude-code", CHAT, 600);
    assert_eq!(tool(&h, &ws, "Bash", json!({})), None);
    assert_eq!(h.asked(&sid), 0);
}

#[test]
fn a_subagent_is_never_asked_and_its_edits_dont_count() {
    let h = H::new();
    let (ws, _) = open(&h);
    let sub = json!({"agent_id": "a1", "agent_type": "worker"});
    assert_eq!(tool(&h, &ws, "Edit", sub.clone()), None);
    h.minutes_pass("claude-code", CHAT, 60);
    assert_eq!(edit(&h, &ws), None, "the first edit of its own");
    h.minutes_pass("claude-code", CHAT, 60);
    assert_eq!(tool(&h, &ws, "Edit", sub), None);
    assert!(edit(&h, &ws).is_some());
}

#[test]
fn it_can_be_changed_and_turned_off() {
    let h = H::new();
    let (ws, _) = open(&h);
    edit(&h, &ws);
    h.minutes_pass("claude-code", CHAT, 45);
    let with = |m: &str| tool_env(&h, &ws, "Bash", json!({}), &[("RCP_CLAUDE_NUDGE_MINUTES", m)]);
    assert_eq!(with("0"), None, "off");
    assert_eq!(with("60"), None);
    assert!(with("40").is_some());
}

#[test]
fn it_doesnt_repeat_what_stop_just_asked() {
    let h = H::new();
    let (ws, sid) = open(&h);
    edit(&h, &ws);
    h.minutes_pass("claude-code", CHAT, 31);
    let stop = json!({"hook_event_name": "Stop", "session_id": CHAT, "cwd": ws, "stop_hook_active": false});
    assert!(h.hook_env(stop.clone(), &[("RCP_CLAUDE_NUDGE_TURNS", "1")]).unwrap().starts_with("BLOCK:"));
    assert_eq!(edit(&h, &ws), None);
    h.minutes_pass("claude-code", CHAT, 31);
    assert!(edit(&h, &ws).is_some());
    assert_eq!(h.hook_env(stop, &[("RCP_CLAUDE_NUDGE_TURNS", "1")]), None, "nor does Stop repeat this one");
    assert_eq!(h.asked(&sid), 2);
}

#[test]
fn an_unbound_folder_leaves_no_trace() {
    let h = H::new();
    let ws = h.ws("repo");
    h.session_start(CHAT, &ws, "startup");
    h.prompt(CHAT, &ws, "hi");
    assert_eq!(edit(&h, &ws), None);
    assert!(!h.home.join("hooks").exists());
}

/// With the runtime gone, a tool call that needs nothing from it neither fails nor spools an outage.
#[test]
fn a_tool_call_asks_the_runtime_only_when_it_is_time() {
    let mut h = H::new();
    let (ws, _) = open(&h);
    h.stop();
    assert_eq!(edit(&h, &ws), None);
    let state = |h: &H| -> Value { serde_json::from_str(&std::fs::read_to_string(h.home.join(format!("hooks/claude-code/{CHAT}.json"))).unwrap()).unwrap() };
    assert_eq!(state(&h)["down_at"], 0, "it never tried");
    h.minutes_pass("claude-code", CHAT, 31);
    assert_eq!(edit(&h, &ws), None);
    assert!(state(&h)["down_at"].as_i64().unwrap() > 0, "now it did");
    assert!(!h.home.join("spool").exists());
}

#[test]
fn parallel_tool_calls_ask_once() {
    let h = H::new();
    let (ws, sid) = open(&h);
    edit(&h, &ws);
    h.minutes_pass("claude-code", CHAT, 31);
    let n = std::thread::scope(|s| {
        let t: Vec<_> = (0..8).map(|_| s.spawn(|| edit(&h, &ws).is_some())).collect();
        t.into_iter().map(|t| t.join().unwrap()).filter(|x| *x).count()
    });
    assert_eq!((n, h.asked(&sid)), (1, 1));
}
