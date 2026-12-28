//! Work a session never checkpointed, recovered from its app's log.

mod common;
use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const SAID: &str = "PRIVATE-CHAT";
const KEY: &str = "sk-live-hunter2";

struct Log {
    path: PathBuf,
    lines: Vec<Value>,
    n: usize,
}

/// A Claude Code log. Times are minutes after 09:00, when the fake clock starts.
impl Log {
    fn new(dir: &Path, name: &str) -> Log {
        Log { path: dir.join(format!("{name}.jsonl")), lines: vec![], n: 0 }
    }
    fn at(min: u32) -> String {
        format!("2026-12-01T{:02}:{:02}:00.000Z", 9 + min / 60, min % 60)
    }
    fn say(&mut self, min: u32, who: &str) {
        self.lines.push(json!({"type": who, "timestamp": Self::at(min), "message": {"role": who, "content": [{"type": "text", "text": format!("{SAID} my key is {KEY}")}]}}));
        self.write();
    }
    /// `ok`: None when the log has no result for it.
    fn tool(&mut self, min: u32, name: &str, input: Value, ok: Option<bool>) {
        self.n += 1;
        let id = format!("toolu_{}", self.n);
        self.lines.push(json!({"type": "assistant", "timestamp": Self::at(min), "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}));
        if let Some(ok) = ok {
            self.lines.push(json!({"type": "user", "timestamp": Self::at(min), "message": {"content": [
                {"type": "tool_result", "tool_use_id": id, "is_error": !ok, "content": format!("{}{SAID} output {KEY}", if ok { "" } else { "Exit code 1\n" })}]}}));
        }
        self.write();
    }
    fn edit(&mut self, min: u32, file: &Path) {
        self.tool(min, "Edit", json!({"file_path": file, "old_string": SAID, "new_string": KEY}), Some(true));
    }
    fn write(&self) {
        std::fs::write(&self.path, self.lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    }
    /// Quiet for long enough to count as stopped.
    fn quiet(&self) {
        let f = std::fs::File::options().write(true).open(&self.path).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
    }
}

fn ev(h: &H, ext: &str, ws: &Path, log: &Log, event: &str, extra: Value) -> Option<String> {
    let mut v = json!({"hook_event_name": event, "session_id": ext, "cwd": ws, "transcript_path": log.path});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    h.hook(v)
}
fn start(h: &H, ext: &str, ws: &Path, log: &Log) -> String {
    sid_of(&ev(h, ext, ws, log, "SessionStart", json!({"source": "startup"})).unwrap())
}
fn turn(h: &H, ext: &str, ws: &Path, log: &Log) {
    ev(h, ext, ws, log, "UserPromptSubmit", json!({"prompt": "go"}));
}
fn checkpoints(h: &H, sid: &str) -> Vec<Value> {
    h.bridge().call("checkpoints/list", json!({"session_id": sid})).unwrap()["checkpoints"].as_array().unwrap().clone()
}
fn private(text: &str) {
    assert!(!text.contains(SAID) && !text.contains(KEY) && !text.contains("hunter2"), "leaked: {text}");
}

#[test]
fn a_limit_leaves_the_facts_for_the_next_agent() {
    let h = H::with_mock(true);
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.user().call("projects/setSync", json!({"project_id": pid, "sink": "pier", "enabled": true})).unwrap();
    let mut log = Log::new(&h.dir, "a");
    let sid = start(&h, "a", &ws, &log);
    turn(&h, "a", &ws, &log);
    log.edit(1, &ws.join("old.rs"));
    h.set_time("2026-12-01T09:05:00Z");
    let (ok, _) = h.bridge_cmd(HOOK, &ws, &["checkpoint", "--session", &sid, "--goal", "Port the parser", "--decision", "keep the AST", "--why", "tools use it", "--verified", "unit tests pass", "--next", "wire the CLI"]);
    assert!(ok);
    // More work in the same turn: the agent has saved during it, yet all of this is at risk.
    log.say(10, "assistant");
    log.edit(11, &ws.join("src/parser.rs"));
    log.edit(12, &ws.join("src/cli.rs"));
    log.tool(13, "Edit", json!({"file_path": ws.join("denied.rs")}), Some(false));
    log.edit(14, &h.dir.join("elsewhere/notes.txt"));
    log.tool(15, "Bash", json!({"command": format!("TOKEN={KEY} cargo test --test {KEY}")}), Some(false));
    log.tool(16, "Bash", json!({"command": format!("curl https://x/?k={KEY}")}), Some(true));
    h.set_time("2026-12-01T09:20:00Z");
    ev(&h, "a", &ws, &log, "StopFailure", json!({"error": "rate_limit"}));

    let all = checkpoints(&h, &sid);
    assert_eq!(all.len(), 2);
    let r = &all[0];
    assert_eq!(r["recovered"]["files"], json!(["src/cli.rs", "src/parser.rs"]), "latest first; not the saved, denied or outside ones");
    assert_eq!(r["recovered"]["reason"], "stop-failure");
    let text = r.to_string();
    private(&text);
    assert!(text.contains("plus 1 outside the project") && !text.contains("elsewhere"), "{text}");
    assert!(text.contains("`cargo test` (failed)") && !text.contains("curl"), "{text}");
    assert!(r["unverified"].as_array().unwrap().iter().all(|x| x["source"] == "runtime_observed"));

    // The next agent sees what was saved and, apart from it, what was found.
    let next = h.session_start("b", &ws, "startup").unwrap();
    private(&next);
    assert!(next.contains("Goal: Port the parser") && next.contains("keep the AST"), "{next}");
    assert!(next.contains("## Work that was never saved") && next.contains("src/parser.rs") && next.contains("NOT verified"), "{next}");
    assert!(next.contains("its turn ended on `rate_limit`") && next.contains("limit.hit"), "{next}");

    // Pier keeps one row per session, so it gets both in one.
    let sent: Vec<Value> = std::fs::read_dir(h.mock.as_ref().unwrap())
        .unwrap()
        .flatten()
        .filter_map(|f| serde_json::from_str(&std::fs::read_to_string(f.path()).ok()?).ok())
        .collect();
    let sent = sent.iter().map(Value::to_string).find(|v| v.contains("rate_limit")).expect("delivered");
    private(&sent);
    assert!(sent.contains("Port the parser") && sent.contains("wire the CLI") && sent.contains("src/parser.rs"), "{sent}");
    assert!(!sent.contains("a.jsonl"), "the log's path stays here: {sent}");

    // The agent still hasn't saved this itself, so it is still asked to.
    let turns = || h.bridge().call("sessions/get", json!({"session_id": sid})).unwrap()["session"]["turns_since_checkpoint"].as_i64().unwrap();
    let before = turns();
    turn(&h, "a", &ws, &log);
    assert_eq!(turns(), before + 1);
    // Once it has, the recovered part is old news.
    h.set_time("2026-12-01T09:30:00Z");
    assert!(h.bridge_cmd(HOOK, &ws, &["checkpoint", "--session", &sid, "--goal", "Parser ported"]).0);
    let later = h.session_start("c", &ws, "startup").unwrap();
    assert!(later.contains("Parser ported") && !later.contains("never saved"), "{later}");
}

#[test]
fn a_session_that_died_silently_is_found_by_the_next_one() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut log = Log::new(&h.dir, "a");
    let sid = start(&h, "a", &ws, &log);
    turn(&h, "a", &ws, &log);
    log.edit(1, &ws.join("a.rs"));
    log.tool(2, "Bash", json!({"command": "npm run build && npm test"}), None);
    // Written to a moment ago: it is at work, not gone.
    let b = h.session_start("b", &ws, "startup").unwrap();
    assert!(!b.contains("never saved") && checkpoints(&h, &sid).is_empty(), "{b}");
    log.quiet();
    let c = h.session_start("c", &ws, "startup").unwrap();
    assert!(c.contains("may still be open") && c.contains("It stopped while running `npm run build + npm test`") && c.contains("a.rs"), "{c}");
    assert!(c.contains("It had saved nothing before"), "{c}");
    // Found once, shown until someone saves.
    let d = h.session_start("d", &ws, "startup").unwrap();
    assert!(d.contains("never saved"));
    assert_eq!(checkpoints(&h, &sid).len(), 1);
    // It was open after all, and did more.
    turn(&h, "a", &ws, &log);
    log.edit(5, &ws.join("b.rs"));
    ev(&h, "a", &ws, &log, "SessionEnd", json!({"reason": "exit"}));
    ev(&h, "a", &ws, &log, "SessionEnd", json!({"reason": "exit"}));
    let all = checkpoints(&h, &sid);
    assert_eq!(all.len(), 2, "the same end twice is one");
    assert_eq!(all[0]["recovered"]["files"], json!(["b.rs", "a.rs"]));
    let e = h.session_start("e", &ws, "startup").unwrap();
    assert_eq!(e.matches("## Work that was never saved").count(), 1, "one entry per session: {e}");
}

#[test]
fn a_turn_that_went_on_after_it_seemed_to_stop_is_read_again() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut log = Log::new(&h.dir, "a");
    let sid = start(&h, "a", &ws, &log);
    turn(&h, "a", &ws, &log);
    log.edit(1, &ws.join("a.rs"));
    log.tool(2, "Bash", json!({"command": "cargo test"}), None);
    log.quiet();
    assert!(h.session_start("b", &ws, "startup").unwrap().contains("a.rs"));
    // The tests took a while. The same turn then did more, and died.
    log.edit(30, &ws.join("b.rs"));
    log.quiet();
    let c = h.session_start("c", &ws, "startup").unwrap();
    assert!(c.contains("b.rs"), "{c}");
    // Talk alone is no new work.
    log.say(31, "assistant");
    log.quiet();
    h.session_start("d", &ws, "startup");
    assert_eq!(checkpoints(&h, &sid).len(), 2);
}

#[test]
fn a_branched_session_does_not_claim_the_work_it_was_copied_from() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut log = Log::new(&h.dir, "fork");
    log.edit(1, &ws.join("parents.rs"));
    h.set_time("2026-12-01T10:00:00Z");
    let sid = start(&h, "fork", &ws, &log);
    turn(&h, "fork", &ws, &log);
    log.edit(61, &ws.join("mine.rs"));
    ev(&h, "fork", &ws, &log, "SessionEnd", json!({"reason": "exit"}));
    assert_eq!(checkpoints(&h, &sid)[0]["recovered"]["files"], json!(["mine.rs"]));
}

#[test]
fn it_never_makes_a_result_up() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut log = Log::new(&h.dir, "a");
    let sid = start(&h, "a", &ws, &log);
    turn(&h, "a", &ws, &log);
    log.edit(1, &ws.join("a.rs"));
    log.tool(2, "Bash", json!({"command": "npm run build 2>&1"}), Some(true));
    log.tool(3, "Bash", json!({"command": "npm test | tail -5"}), Some(true));
    log.tool(4, "Bash", json!({"command": "npm run dev", "run_in_background": true}), Some(true));
    log.tool(5, "Bash", json!({"command": "git push"}), Some(false));
    // Denied: it never ran, so it didn't fail either.
    let last = log.lines.last_mut().unwrap();
    last["message"]["content"][0]["content"] = json!("The user doesn't want to proceed with this tool use.");
    // Written twice, answered once.
    let again = log.lines[log.lines.len() - 2].clone();
    log.lines.push(again);
    log.write();
    ev(&h, "a", &ws, &log, "SessionEnd", json!({"reason": "exit"}));
    let text = checkpoints(&h, &sid)[0].to_string();
    assert!(text.contains("`npm run build`, `npm test` (result unclear), `npm run dev` (result unclear), `git push` (result unclear)."), "{text}");
    assert!(!text.contains("It stopped while"), "{text}");
}

#[test]
fn nothing_is_made_of_nothing() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut log = Log::new(&h.dir, "a");
    let sid = start(&h, "a", &ws, &log);
    turn(&h, "a", &ws, &log);
    log.say(1, "user");
    log.tool(2, "Read", json!({"file_path": ws.join("a.rs")}), Some(true));
    log.tool(3, "Bash", json!({"command": "npm test"}), Some(true));
    ev(&h, "a", &ws, &log, "SessionEnd", json!({"reason": "exit"}));
    assert!(checkpoints(&h, &sid).is_empty(), "reading and testing leaves nothing behind");
    // Broken, missing and empty logs never get in the way.
    std::fs::write(&log.path, "{not json\n\n[]\n{\"type\":\"user\"}\n\u{0}").unwrap();
    ev(&h, "a", &ws, &log, "StopFailure", json!({"error": "server_error"}));
    std::fs::remove_file(&log.path).unwrap();
    ev(&h, "a", &ws, &log, "StopFailure", json!({"error": "server_error"}));
    assert!(checkpoints(&h, &sid).is_empty());
    assert!(h.session_start("b", &ws, "startup").unwrap().contains("rcp-memory"));
}

#[test]
fn it_can_be_turned_off_and_stays_inside_the_project() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut log = Log::new(&h.dir, "a");
    let off = [("RCP_CLAUDE_RECOVER", "0")];
    let path = log.path.clone();
    let input = |e: &str| json!({"hook_event_name": e, "session_id": "a", "cwd": ws, "transcript_path": path, "source": "startup", "prompt": "go", "error": "rate_limit"});
    let sid = sid_of(&h.hook_env(input("SessionStart"), &off).unwrap());
    h.hook_env(input("UserPromptSubmit"), &off);
    log.edit(1, &ws.join("a.rs"));
    log.quiet();
    h.hook_env(input("StopFailure"), &off);
    h.hook_env(input("SessionEnd"), &off);
    // Another session has it on, but this one's log was never named.
    h.session_start("b", &ws, "startup");
    assert!(checkpoints(&h, &sid).is_empty());

    // A project next door knows nothing of it.
    let other = h.ws("other");
    h.bind(&other);
    let mut log = Log::new(&h.dir, "c");
    start(&h, "c", &ws, &log);
    turn(&h, "c", &ws, &log);
    log.edit(1, &ws.join("a.rs"));
    log.quiet();
    let o = h.session_start("o", &other, "startup").unwrap();
    assert!(!o.contains("never saved"), "{o}");
    let mine = h.session_start("m", &ws, "startup").unwrap();
    assert!(mine.contains("never saved"), "{mine}");
}

#[test]
fn a_worktree_file_reads_the_same_from_anywhere() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let wt = h.ws("repo/.worktrees/fix");
    std::fs::write(wt.join(".git"), "gitdir: x").unwrap();
    let mut log = Log::new(&h.dir, "a");
    let sid = start(&h, "a", &wt, &log);
    turn(&h, "a", &wt, &log);
    log.edit(1, &wt.join("src/deep/a.rs"));
    ev(&h, "a", &wt, &log, "SessionEnd", json!({"reason": "exit"}));
    assert_eq!(checkpoints(&h, &sid)[0]["recovered"]["files"], json!(["src/deep/a.rs"]));
}

#[test]
fn a_big_checkpoint_is_never_pushed_out_by_recovered_work() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut log = Log::new(&h.dir, "a");
    let sid = start(&h, "a", &ws, &log);
    turn(&h, "a", &ws, &log);
    let goal = format!("G{}", "x".repeat(3900));
    let next = format!("N{}", "y".repeat(1500));
    assert!(h.bridge_cmd(HOOK, &ws, &["checkpoint", "--session", &sid, "--goal", &goal, "--next", &next]).0);
    for i in 0..60 {
        log.edit(1 + i, &ws.join(format!("src/a_rather_long_folder_name/file_number_{i}.rs")));
    }
    ev(&h, "a", &ws, &log, "SessionEnd", json!({"reason": "exit"}));
    let r = &checkpoints(&h, &sid)[0];
    assert_eq!(r["recovered"]["files"].as_array().unwrap().len(), 40);
    assert!(r["unverified"].as_array().unwrap().iter().all(|x| x["text"].as_str().unwrap().chars().count() <= 235));
    assert!(r["unverified"][1]["text"].as_str().unwrap().contains("more"), "{r}");
    let b = h.session_start("b", &ws, "startup").unwrap();
    assert!(b.contains(&goal) && b.contains("recovered_work"), "the saved one first, the rest named: {b}");
}

fn codex(h: &H, ws: &Path, log: &Path, event: &str) -> Option<String> {
    h.hook_bin(CODEX, json!({"hook_event_name": event, "session_id": "cx", "cwd": ws, "transcript_path": log, "source": "startup", "prompt": "go"}), &[])
}
fn change(path: PathBuf, detail: Value) -> Value {
    let mut c = json!({"type": "FileChange", "status": "completed", "changes": {}});
    c["changes"][path.to_str().unwrap()] = detail;
    c
}
fn item(min: u32, item: Value) -> Value {
    json!({"timestamp": Log::at(min), "type": "event_msg", "payload": {"type": "item_completed", "item": item}})
}

#[test]
fn codex_logs_work_too_and_claude_picks_it_up() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let log = h.dir.join("rollout-cx.jsonl");
    std::fs::write(&log, "").unwrap();
    let sid = sid_of(&codex(&h, &ws, &log, "SessionStart").unwrap());
    codex(&h, &ws, &log, "UserPromptSubmit");
    let call = |min: u32, kind: &str, id: &str| json!({"timestamp": Log::at(min), "type": "response_item", "payload": {"type": kind, "name": "exec", "call_id": id, "input": KEY, "output": KEY}});
    let mut lines = vec![
        call(1, "custom_tool_call", "1"),
        item(1, json!({"type": "UserMessage", "content": [{"type": "text", "text": SAID}]})),
        item(2, change(ws.join("src/a.py"), json!({"type": "update", "unified_diff": KEY, "move_path": ws.join("src/b.py")}))),
        item(3, json!({"type": "CommandExecution", "status": "failed", "command": ["/bin/zsh", "-lc", format!("KEY={KEY} python3 -m pytest -q")], "aggregated_output": SAID})),
        call(3, "custom_tool_call_output", "1"),
        call(4, "custom_tool_call", "2"),
        item(5, json!({"type": "CommandExecution", "status": "completed", "command": ["git", "push", KEY]})),
    ];
    let save = |lines: &[Value]| {
        std::fs::write(&log, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        std::fs::File::options().write(true).open(&log).unwrap().set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
    };
    save(&lines);
    let n = h.session_start("claude", &ws, "startup").unwrap();
    private(&n);
    assert!(n.contains("from a Codex session's log") && n.contains("src/a.py") && n.contains("src/b.py"), "{n}");
    assert!(n.contains("`python3 pytest` (failed), `git push`") && n.contains("It stopped while running a command"), "{n}");
    private(&checkpoints(&h, &sid)[0].to_string());

    // The turn ended, so the open call is not what it stopped on.
    codex(&h, &ws, &log, "UserPromptSubmit");
    lines.push(json!({"timestamp": Log::at(6), "type": "event_msg", "payload": {"type": "turn_aborted", "reason": "interrupted"}}));
    save(&lines);
    let n = h.session_start("claude-2", &ws, "startup").unwrap();
    assert!(n.contains("src/a.py") && !n.contains("It stopped while"), "{n}");
}

#[test]
fn a_codex_limit_needs_no_wait() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let log = h.dir.join("rollout-cx.jsonl");
    std::fs::write(&log, "").unwrap();
    codex(&h, &ws, &log, "SessionStart");
    codex(&h, &ws, &log, "UserPromptSubmit");
    let edit = item(2, change(ws.join("a.py"), json!({"type": "add"})));
    let hit = json!({"timestamp": Log::at(3), "type": "event_msg", "payload": {"type": "token_count", "rate_limits":
        {"primary": {"used_percent": 100.0, "window_minutes": 300, "resets_at": 4_000_000_000i64}, "rate_limit_reached_type": "primary"}}});
    std::fs::write(&log, format!("{edit}\n{hit}\n")).unwrap();
    let n = h.session_start("claude", &ws, "startup").unwrap();
    assert!(n.contains("never saved") && n.contains("a.py"), "{n}");
}

#[test]
fn the_runtime_checks_what_it_is_given() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let mut b = h.bridge();
    let sid = b.call("sessions/register", json!({"client": "claude-code", "external_id": "a", "cwd": ws})).unwrap()["session"]["id"].clone();
    let mut add = |r: Value| b.call("checkpoints/append", json!({"event_id": "ckpt_x", "session_id": sid, "recovered": r}));
    assert!(add(json!({"through": "soon"})).is_err());
    assert!(add(json!({"through": "2026-12-01T09:00:00Z", "files": vec!["a"; 101]})).is_err());
    assert!(add(json!({"through": "2026-12-01T09:00:00Z", "files": [""]})).is_err());
    assert!(h.bridge().call("sessions/unsaved", json!({})).is_err());
    let r = h.bridge().call("sessions/unsaved", json!({"project_id": pid})).unwrap();
    assert_eq!(r["sessions"], json!([]), "no turn, nothing to look for");
}
