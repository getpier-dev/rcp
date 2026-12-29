//! Codex adapter, driven with hook payloads in the exact shape captured from
//! Codex CLI 0.167.0 (see demo/codex/run.sh for the live run), plus the
//! cross-agent case: what Claude Code recorded, Codex receives, and back.

mod common;
use common::*;
use serde_json::{json, Value};
use std::path::Path;

fn cx_start(h: &H, sid: &str, cwd: &Path, source: &str) -> Option<String> {
    h.hook_bin(CODEX, json!({"hook_event_name": "SessionStart", "session_id": sid, "cwd": cwd, "source": source,
        "model": "gpt-5", "permission_mode": "default", "transcript_path": "/tmp/rollout.jsonl"}), &[])
}
fn cx(h: &H, v: Value) -> Option<String> {
    h.hook_bin(CODEX, v, &[])
}

#[test]
fn codex_session_gets_rules_at_startup_and_after_auto_compaction() {
    let mut h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let m = marker("CODEX-RULE");
    h.remember(&pid, &format!("Keep track of failed approaches. {m}"), json!({}));
    let first = cx_start(&h, "019b-codex-1", &ws, "startup").expect("packet");
    assert!(first.contains(&m) && first.contains("rcp-codex") && first.contains("checkpoint --session"), "{first}");
    let sid = sid_of(&first);
    // Codex fires PreCompact(auto) → PostCompact → SessionStart(compact) on auto-compaction.
    cx(&h, json!({"hook_event_name": "PreCompact", "session_id": "019b-codex-1", "cwd": ws, "trigger": "auto", "turn_id": "t1"}));
    h.restart();
    let after = cx_start(&h, "019b-codex-1", &ws, "compact").expect("packet after compaction");
    assert!(after.contains(&m) && after.contains("event=\"session.compact\""));
    assert_eq!(sid_of(&after), sid);
    let s = h.rcp_session("codex", "019b-codex-1");
    assert_eq!(s["client"], "codex");
    let ev = h.bridge().call("events/list", json!({"session_id": sid})).unwrap();
    let kinds: Vec<&str> = ev["events"].as_array().unwrap().iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(kinds.contains(&"codex.PreCompact") && kinds.contains(&"codex.SessionStart"), "{kinds:?}");
}

#[test]
fn claude_and_codex_share_rules_and_checkpoints_both_ways() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let rule = marker("SHARED-RULE");
    h.remember(&pid, &rule, json!({}));

    // Claude Code session records a checkpoint through its bridge.
    let c_sid = sid_of(&h.session_start("claude-A", &ws, "startup").unwrap());
    let goal_c = marker("FROM-CLAUDE");
    let (ok, out) = h.bridge_cmd(HOOK, &ws, &["checkpoint", "--session", &c_sid, "--goal", &goal_c, "--tried", "regex parser", "--why-ruled-out", "nested quotes"]);
    assert!(ok, "{out}");

    // A Codex session in the same project receives the rule and Claude's checkpoint.
    let cx_pkt = cx_start(&h, "codex-B", &ws, "startup").unwrap();
    assert!(cx_pkt.contains(&rule) && cx_pkt.contains(&goal_c), "{cx_pkt}");
    assert!(cx_pkt.contains("nested quotes") && cx_pkt.contains("from another session"));
    let x_sid = sid_of(&cx_pkt);
    assert_ne!(x_sid, c_sid);

    // Codex writes back through its own bridge; a fresh Claude session sees it.
    let goal_x = marker("FROM-CODEX");
    let (ok, out) = h.bridge_cmd(CODEX, &ws, &["checkpoint", "--session", &x_sid, "--goal", &goal_x, "--unverified", "windows build"]);
    assert!(ok && out.contains("saved locally"), "{out}");
    let back = h.session_start("claude-C", &ws, "startup").unwrap();
    assert!(back.contains(&goal_x) && back.contains("windows build") && !back.contains(&goal_c), "latest checkpoint wins: {back}");
    // Provenance: the checkpoint is attributed to the Codex session that wrote it.
    let l = h.bridge().call("checkpoints/list", json!({"project_id": pid})).unwrap();
    assert_eq!(l["checkpoints"][0]["session_id"], x_sid.as_str());
    assert_eq!(h.bridge().call("sessions/get", json!({"session_id": x_sid})).unwrap()["session"]["client"], "codex");
}

#[test]
fn codex_subagents_are_scoped_linked_and_nudged() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let all = marker("ALL");
    let worker = marker("DEFAULT-AGENT");
    let lead_only = marker("LEAD");
    h.remember(&pid, &all, json!({}));
    h.remember(&pid, &worker, json!({"audience": "delegated", "agent_type": "default"}));
    h.remember(&pid, &lead_only, json!({"audience": "main"}));
    let lead = sid_of(&cx_start(&h, "codex-lead", &ws, "startup").unwrap());
    // Codex: subagent hooks carry the parent's session_id plus agent_id/agent_type.
    let kid = cx(&h, json!({"hook_event_name": "SubagentStart", "session_id": "codex-lead", "cwd": ws, "turn_id": "t1",
        "agent_id": "019b-agent-1", "agent_type": "default", "permission_mode": "default", "model": "gpt-5"})).expect("child packet");
    assert!(kid.contains(&all) && kid.contains(&worker) && !kid.contains(&lead_only), "{kid}");
    let kid_sid = sid_of(&kid);
    let s = h.bridge().call("sessions/get", json!({"session_id": kid_sid})).unwrap();
    assert_eq!(s["session"]["parent_id"], lead.as_str());
    assert_eq!(s["session"]["lineage_source"], "codex:SubagentStart");
    let stop = json!({"hook_event_name": "SubagentStop", "session_id": "codex-lead", "cwd": ws, "turn_id": "t1",
        "agent_id": "019b-agent-1", "agent_type": "default", "stop_hook_active": false, "last_assistant_message": "done"});
    let nudge = cx(&h, stop.clone()).unwrap();
    assert!(nudge.starts_with("BLOCK:") && nudge.contains("rcp-codex") && nudge.contains(&kid_sid), "{nudge}");
    let (ok, _) = h.bridge_cmd(CODEX, &ws, &["checkpoint", "--session", &kid_sid, "--goal", "counted lines"]);
    assert!(ok);
    assert_eq!(cx(&h, stop), None, "no nudge once the child checkpointed");
}

#[test]
fn codex_never_links_into_another_clients_session() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let m = marker("RULE");
    h.remember(&pid, &m, json!({}));
    // A Claude session with id X exists; a Codex SubagentStart naming parent X must not link to it.
    h.session_start("shared-id-X", &ws, "startup").unwrap();
    let r = cx(&h, json!({"hook_event_name": "SubagentStart", "session_id": "shared-id-X", "cwd": ws, "agent_id": "a1", "agent_type": "default"}));
    assert_eq!(r, None, "lineage is per client; nothing is guessed");
    // Unbound folder: nothing for Codex either.
    let other = h.ws("other/repo");
    assert_eq!(cx_start(&h, "codex-elsewhere", &other, "startup"), None);
}

#[test]
fn codex_outage_is_spooled_per_client_and_replayed() {
    let mut h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.remember(&pid, "r", json!({}));
    cx_start(&h, "cx", &ws, "startup").unwrap();
    h.stop();
    let warn = cx_start(&h, "cx", &ws, "compact").unwrap();
    assert!(warn.contains("NOT restored"));
    assert!(h.home.join("spool/codex").read_dir().unwrap().count() == 1);
    h.start();
    let pkt = cx_start(&h, "cx", &ws, "resume").unwrap();
    assert!(pkt.contains("adapter_unavailable"), "{pkt}");
    assert_eq!(h.home.join("spool/codex").read_dir().unwrap().count(), 0);
}

/// A Codex rollout tail with one token_count event carrying rate_limits.
fn rollout(dir: &Path, primary: f64, reached: Option<&str>) -> std::path::PathBuf {
    let p = dir.join("rollout.jsonl");
    let far = 4_000_000_000i64; // resets far in the future
    let line = json!({"type": "event_msg", "payload": {"type": "token_count", "rate_limits": {
        "primary": {"used_percent": primary, "window_minutes": 300, "resets_at": far},
        "secondary": {"used_percent": 40.0, "window_minutes": 10080, "resets_at": far},
        "rate_limit_reached_type": reached}}});
    std::fs::write(&p, format!("{{\"type\":\"session_meta\"}}\n{line}\n")).unwrap();
    p
}

#[test]
fn codex_near_limit_warns_nudges_and_records_the_hit() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.remember(&pid, "r", json!({}));
    let roll = rollout(&h.home, 20.0, None);
    let base = json!({"session_id": "cx-lim", "cwd": ws, "transcript_path": roll});
    let with = |ev: &str, extra: Value| {
        let mut v = base.clone();
        v["hook_event_name"] = json!(ev);
        for (k, x) in extra.as_object().unwrap() { v[k] = x.clone(); }
        v
    };
    let sid = sid_of(&cx(&h, with("SessionStart", json!({"source": "startup"}))).unwrap());
    // Low usage: ordinary turn adds nothing; Stop does not nudge (turn-count nudge needs 3 turns).
    assert_eq!(cx(&h, with("UserPromptSubmit", json!({"prompt": "go"}))), None);
    assert_eq!(cx(&h, with("Stop", json!({"stop_hook_active": false}))), None);
    // 91% of the 5h window: the next prompt carries a warning, and Stop asks for a checkpoint.
    rollout(&h.home, 91.0, None);
    let warn = cx(&h, with("UserPromptSubmit", json!({"prompt": "go on"}))).expect("warning");
    assert!(warn.contains("<rcp-usage>") && warn.contains("5h 91%") && warn.contains(&format!("checkpoint --session {sid}")), "{warn}");
    let stop = cx(&h, with("Stop", json!({"stop_hook_active": false}))).unwrap();
    assert!(stop.starts_with("BLOCK:") && stop.contains("nearly used up"), "{stop}");
    assert_eq!(cx(&h, with("Stop", json!({"stop_hook_active": true}))), None, "never loops");
    let (ok, _) = h.bridge_cmd(CODEX, &ws, &["checkpoint", "--session", &sid, "--goal", "saved before the limit"]);
    assert!(ok);
    assert_eq!(cx(&h, with("Stop", json!({"stop_hook_active": false}))), None, "nothing unsaved, no nudge");
    // Codex reports the limit reached: recorded once as a gap, visible to the next session.
    rollout(&h.home, 100.0, Some("primary"));
    cx(&h, with("UserPromptSubmit", json!({"prompt": "more"})));
    cx(&h, with("UserPromptSubmit", json!({"prompt": "more"})));
    let ev = h.bridge().call("events/list", json!({"session_id": sid})).unwrap();
    let hits: Vec<&Value> = ev["events"].as_array().unwrap().iter().filter(|e| e["kind"] == "limit.hit").collect();
    assert_eq!(hits.len(), 1, "deduplicated per limit window");
    let next = h.session_start("claude-next", &ws, "startup").unwrap();
    assert!(next.contains("limit.hit") && next.contains("usage limit reached (primary"), "{next}");
}

#[test]
fn claude_stop_failure_and_statusline_usage_are_tracked() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.remember(&pid, "r", json!({}));
    let sid = sid_of(&h.session_start("cl-lim", &ws, "startup").unwrap());
    // Status line (opt-in) caches usage; Claude hooks themselves carry none.
    let far = 4_000_000_000i64;
    let sl = json!({"session_id": "cl-lim", "rate_limits": {"five_hour": {"used_percentage": 93.0, "resets_at": far}, "seven_day": {"used_percentage": 41.2, "resets_at": far}}});
    let mut cmd = std::process::Command::new(HOOK);
    cmd.arg("statusline").env("RCP_HOME", &h.home).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(sl.to_string().as_bytes()).unwrap();
    let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(out.trim(), "RCP · 5h 93% · weekly 41%");
    let warn = h.prompt("cl-lim", &ws, "continue").expect("usage warning");
    assert!(warn.contains("5h 93%") && warn.contains("rcp-usage"), "{warn}");
    // The turn then dies on the rate limit: StopFailure records a gap with what is at risk.
    h.hook(json!({"hook_event_name": "StopFailure", "session_id": "cl-lim", "cwd": ws, "error": "rate_limit",
        "error_details": "429 Too Many Requests", "last_assistant_message": "API Error: Rate limit reached"}));
    h.hook(json!({"hook_event_name": "StopFailure", "session_id": "cl-lim", "cwd": ws, "error": "server_error"}));
    h.hook(json!({"hook_event_name": "Notification", "session_id": "cl-lim", "cwd": ws, "notification_type": "quota_auto_resume_fired", "message": "Resuming"}));
    let ev = h.bridge().call("events/list", json!({"session_id": sid})).unwrap();
    let kinds: Vec<&str> = ev["events"].as_array().unwrap().iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(kinds.contains(&"limit.hit") && kinds.contains(&"turn_failed") && kinds.contains(&"claude.Notification"), "{kinds:?}");
    let resumed = h.session_start("cl-lim", &ws, "resume").unwrap();
    assert!(resumed.contains("ended on `rate_limit` (429 Too Many Requests)") && resumed.contains("turn(s) since the last checkpoint"), "{resumed}");
    // Disabled: no warnings when LIMIT_WARN=0 (a reported limit hit is still recorded).
    let quiet = h.hook_env(json!({"hook_event_name": "UserPromptSubmit", "session_id": "cl-lim", "cwd": ws, "prompt": "x"}), &[("RCP_CLAUDE_LIMIT_WARN", "0")]);
    assert!(quiet.is_none_or(|q| !q.contains("rcp-usage")));
}

#[test]
fn a_long_turn_is_asked_for_a_checkpoint_with_a_tool_result() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let chat = "019b-long";
    let sid = sid_of(&cx_start(&h, chat, &ws, "startup").unwrap());
    // As Codex CLI 0.167.0 sends them.
    let tool = |name: &str, command: &str, response: &str, extra: Value| {
        let mut v = json!({"hook_event_name": "PostToolUse", "session_id": chat, "turn_id": "t1", "cwd": ws, "transcript_path": "/tmp/rollout.jsonl",
            "tool_name": name, "tool_input": {"command": command}, "tool_response": response, "tool_use_id": "exec-1"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        cx(&h, v)
    };
    let patch = "*** Begin Patch\n*** Add File: a.txt\n+one\n*** End Patch";
    let edit = |extra: Value| tool("apply_patch", patch, "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess.", extra);
    let ls = || tool("Bash", "ls", "a.txt\n", json!({}));
    ls();
    tool("apply_patch", patch, "Exit code: 1\nWall time: 0 seconds\nOutput:\nInvalid patch", json!({}));
    edit(json!({"agent_id": "a1", "agent_type": "default"}));
    h.minutes_pass("codex", chat, 60);
    assert_eq!(ls(), None, "a failed patch and a subagent's are no reason");
    assert_eq!(edit(json!({})), None);
    h.minutes_pass("codex", chat, 31);
    assert_eq!(edit(json!({"agent_id": "a1"})), None, "a subagent isn't asked");
    let ask = ls().expect("asked");
    assert!(ask.contains("31 minutes") && ask.contains("rcp-codex") && ask.contains(&sid), "{ask}");
    assert_eq!(edit(json!({})), None, "once");
    h.now();
    assert!(h.bridge_cmd(CODEX, &ws, &["checkpoint", "--session", &sid, "--goal", "g"]).0);
    h.minutes_pass("codex", chat, 31);
    assert_eq!(ls(), None, "saved, and nothing changed since");
    assert_eq!(h.asked(&sid), 1);
}
