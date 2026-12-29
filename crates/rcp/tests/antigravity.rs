//! Antigravity adapter, driven with payloads in the shape Antigravity documents
//! (https://antigravity.google/docs/hooks), as the app (2.43.1) sends it, and a log like it writes.

mod common;
use common::*;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

struct Chat<'a> {
    h: &'a H,
    ws: PathBuf,
    id: String,
    root: String,
    log: PathBuf,
    last: String,
}

impl<'a> Chat<'a> {
    fn new(h: &'a H, ws: &Path, id: &str) -> Chat<'a> {
        let log = h.dir.join(format!("{id}.jsonl"));
        std::fs::write(&log, "").unwrap();
        Chat { h, ws: ws.into(), id: id.into(), root: id.into(), log, last: String::new() }
    }
    fn log(&self, kind: &str) {
        let mut f = std::fs::OpenOptions::new().append(true).open(&self.log).unwrap();
        writeln!(f, "{}", json!({"step_index": 0, "source": "SYSTEM", "type": kind, "status": "DONE", "content": "…"})).unwrap();
    }
    fn hook(&self, event: &str, extra: Value) -> Value {
        let mut v = json!({"hookEventName": event, "cwd": self.ws, "conversationId": self.id, "rootConversationId": self.root,
            "workspacePaths": [self.ws], "transcriptPath": self.log, "artifactDirectoryPath": "/tmp/x", "modelName": "gemini-3.6-flash-medium",
            "lastUserInput": self.last});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        self.h.hook_json(ANTIGRAVITY, &v)
    }
    fn say(&mut self, text: &str) -> Option<String> {
        self.last = text.into();
        self.log("USER_INPUT");
        self.call()
    }
    /// One model call, then its reply in the log.
    fn call(&self) -> Option<String> {
        let r = self.hook("PreInvocation", json!({"invocationNum": 0, "initialNumSteps": 1}));
        self.log("PLANNER_RESPONSE");
        if r == json!({}) {
            return None;
        }
        assert_eq!(r["injectSteps"].as_array().unwrap().len(), 1);
        Some(r["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap().into())
    }
    fn stop(&self, extra: Value) -> Option<String> {
        let mut v = json!({"executionNum": 0, "terminationReason": "NO_TOOL_CALL", "error": "", "fullyIdle": true, "continuationActive": false});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        let r = self.hook("Stop", v);
        (r["decision"] == "continue").then(|| r["reason"].as_str().unwrap().into())
    }
}

#[test]
fn rules_come_at_the_start_and_right_after_a_compaction() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let m = marker("AG-RULE");
    h.remember(&pid, &m, json!({}));
    let mut c = Chat::new(&h, &ws, "ec33ebf9");
    let first = c.say("fix the bug").expect("packet");
    assert!(first.contains(&m) && first.contains("event=\"session.start\"") && first.contains("Don't try there first") && first.contains("BypassSandbox: true"), "{first}");
    let sid = sid_of(&first);
    assert_eq!(c.call(), None, "once, not on every model call");
    c.log("CHECKPOINT");
    let after = c.call().expect("packet before the next model call");
    assert!(after.contains(&m) && after.contains("event=\"session.compact\""), "{after}");
    assert_eq!(sid_of(&after), sid);
    assert_eq!(c.call(), None);
    assert_eq!(h.kinds(&sid).iter().filter(|k| *k == "turn").count(), 1, "model calls are not turns");
    c.say("fix the bug");
    assert_eq!(h.kinds(&sid).iter().filter(|k| *k == "turn").count(), 2, "the same words again are a new turn");
}

#[test]
fn changes_and_handoffs_come_with_the_prompt() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let due = marker("DUE");
    h.commit_to(&pid, &due, json!({"event": "handoff"}));
    let mut c = Chat::new(&h, &ws, "a");
    assert!(!c.say("hi").unwrap().contains(&due));
    let new = marker("NEW");
    h.remember(&pid, &new, json!({}));
    assert!(c.say("go on").unwrap().contains(&new));
    assert_eq!(c.say("go on"), None);
    assert!(c.say("handoff").unwrap().contains(&due));
}

#[test]
fn an_older_chat_is_caught_up_and_an_unbound_one_gets_nothing() {
    let h = H::new();
    let ws = h.ws("repo");
    let mut c = Chat::new(&h, &ws, "a");
    c.log("PLANNER_RESPONSE");
    assert_eq!(c.say("hi"), None);
    let pid = h.bind(&ws);
    h.remember(&pid, "r", json!({}));
    assert_eq!(c.call(), None);
    assert!(c.say("hi").unwrap().contains("event=\"session.resume\""));
}

#[test]
fn stop_asks_for_a_checkpoint_once_and_only_when_the_agent_is_done() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut c = Chat::new(&h, &ws, "a");
    let sid = sid_of(&c.say("1").unwrap());
    c.say("2");
    assert_eq!(c.stop(json!({})), None);
    c.say("3");
    assert_eq!(c.stop(json!({"terminationReason": "USER_CANCELED"})), None);
    assert_eq!(c.stop(json!({"fullyIdle": false})), None);
    assert_eq!(c.stop(json!({"continuationActive": true, "executionNum": 1})), None);
    let ask = c.stop(json!({})).expect("asked");
    assert!(ask.contains("rcp-antigravity") && ask.contains(&sid), "{ask}");
    assert_eq!(c.stop(json!({})), None, "not twice in a row");
    let (ok, _) = h.bridge_cmd(ANTIGRAVITY, &ws, &["checkpoint", "--session", &sid, "--goal", "from antigravity"]);
    assert!(ok);
    assert!(h.session_start("claude", &ws, "startup").unwrap().contains("from antigravity"));
    assert_eq!(c.stop(json!({"terminationReason": "ERROR", "error": "quota used up"})), None);
    assert!(h.kinds(&sid).contains(&"turn_failed".into()));
}

#[test]
fn a_subagent_gets_its_own_session_under_its_top_level_chat() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let lead_only = marker("LEAD");
    h.remember(&pid, "all", json!({}));
    h.remember(&pid, &lead_only, json!({"audience": "main"}));
    let mut top = Chat::new(&h, &ws, "top");
    let lead = sid_of(&top.say("go").unwrap());
    let mut kid = Chat::new(&h, &ws, "kid");
    kid.root = "top".into();
    let p = kid.say("count lines").expect("child packet");
    assert!(!p.contains(&lead_only) && p.contains("event=\"subagent.start\""), "{p}");
    let kid_sid = sid_of(&p);
    let s = h.bridge().call("sessions/get", json!({"session_id": kid_sid})).unwrap();
    assert_eq!(s["session"]["parent_id"], lead.as_str());
    assert_eq!(s["session"]["turns_since_checkpoint"], 0);
    assert_eq!(kid.call(), None);
    kid.log("CHECKPOINT");
    assert_eq!(sid_of(&kid.call().expect("after its own compaction")), kid_sid);
    assert!(kid.stop(json!({})).unwrap().contains(&kid_sid));
    assert_eq!(kid.stop(json!({})), None);
    // A subagent of a chat RCP never saw is left alone, not taken for a chat of its own.
    let mut lost = Chat::new(&h, &ws, "lost");
    lost.root = "never-seen".into();
    assert_eq!(lost.say("x"), None);
    assert!(h.rcp_session("antigravity", "lost").is_null());
}

#[test]
fn an_outage_is_said_once_and_made_up_for() {
    let mut h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    let m = marker("RULE");
    h.remember(&pid, &m, json!({}));
    h.stop();
    let log = {
        let mut c = Chat::new(&h, &ws, "a");
        assert!(c.say("hi").unwrap().contains("NOT restored"));
        assert_eq!(c.say("still there?"), None);
        c.log.clone()
    };
    h.start();
    let mut c = Chat { h: &h, ws, id: "a".into(), root: "a".into(), log, last: String::new() };
    let t = c.say("and now?").unwrap();
    assert!(t.contains(&m) && t.contains("adapter_unavailable"), "{t}");
}

#[test]
fn it_works_without_a_log_and_answers_broken_input() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut c = Chat::new(&h, &ws, "a");
    c.log = h.dir.join("missing/transcript.jsonl");
    c.last = "one".into();
    let r = c.hook("PreInvocation", json!({}));
    assert!(r["injectSteps"].is_array());
    assert_eq!(c.hook("PreInvocation", json!({})), json!({}));
    for v in [json!(null), json!({}), json!({"conversationId": 3})] {
        assert_eq!(h.hook_json(ANTIGRAVITY, &v), json!({}));
    }
}

/// The app runs the model's command without the hook's RCP_HOME, so the command has to name it.
#[test]
fn the_command_in_the_packet_reaches_the_same_rcpd() {
    let h = H::new();
    let ws = h.ws("a repo");
    h.bind(&ws);
    let mut chat = Chat::new(&h, &ws, "conv-home");
    let text = chat.say("hi").unwrap();
    let from = text.find("running in your shell: `").unwrap() + 24;
    let line = &text[from..from + text[from..].find(" --decision").unwrap()];
    let run = |line: &str| {
        let (sh, flags) = if cfg!(windows) { ("powershell", &["-NoProfile", "-Command"][..]) } else { ("sh", &["-c"][..]) };
        std::process::Command::new(sh).args(flags).arg(line).current_dir(&ws)
            .env("HOME", &h.dir).env("USERPROFILE", &h.dir).env_remove("RCP_HOME").env_remove("RCP_SOCKET").output().unwrap()
    };
    let o = run(line);
    assert!(o.status.success(), "{line}: {o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("saved locally"), "{o:?}");
    let at = line.find(" --home ").unwrap();
    let without = format!("{}{}", &line[..at], &line[at + line[at..].find(" checkpoint").unwrap()..]);
    assert!(!run(&without).status.success(), "without the folder it finds no rcpd: {without}");
}

#[test]
fn unsaved_work_is_found_from_what_the_tools_did() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut c = Chat::new(&h, &ws, "conv-1");
    let done = |c: &Chat, name: &str, args: Value, extra: Value| {
        let mut v = json!({"toolCall": {"id": "1", "name": name, "args": args}, "error": ""});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        assert_eq!(c.hook("PostToolUse", v), json!({}));
    };
    let write = |f: &str| json!({"Path": ws.join(f), "Content": "hunter2"});
    done(&c, "write_file", write("early.rs"), json!({}));
    assert!(!h.home.join("journal").exists(), "nothing before RCP greeted the chat");
    c.say("go");
    done(&c, "write_file", write("src/a.rs"), json!({}));
    done(&c, "write_file", write("src/no.rs"), json!({"error": "denied"}));
    done(&c, "run_command", json!({"CommandLine": "TOKEN=hunter2 npm test -- --token hunter2"}), json!({"result": "Command exited with code 1.\n\nCommand output:\nhunter2"}));
    // A subagent's edits aren't its parent's to report.
    let mut sub = Chat::new(&h, &ws, "conv-2");
    sub.root = "conv-1".into();
    sub.say("look");
    done(&sub, "write_file", write("src/sub.rs"), json!({}));
    c.stop(json!({"terminationReason": "ERROR", "error": "quota"}));
    let next = h.session_start("claude", &ws, "startup").unwrap();
    assert!(next.contains("an Antigravity session's log") && next.contains("src/a.rs"), "{next}");
    assert!(!next.contains("src/no.rs") && !next.contains("src/sub.rs") && !next.contains("hunter2"), "{next}");
    assert!(next.contains("`npm test` (failed)"), "{next}");
}

#[test]
fn a_long_turn_is_asked_for_a_checkpoint_before_the_next_model_call() {
    let h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    let mut c = Chat::new(&h, &ws, "long");
    let sid = sid_of(&c.say("go").unwrap());
    let write = |c: &Chat| {
        let v = json!({"toolCall": {"id": "1", "name": "write_file", "args": {"Path": ws.join("a.rs")}}, "error": ""});
        assert_eq!(c.hook("PostToolUse", v), json!({}), "this hook can't add anything");
    };
    write(&c);
    assert_eq!(c.call(), None);
    h.minutes_pass("antigravity", "long", 31);
    let ask = c.call().expect("asked");
    assert!(ask.contains("31 minutes") && ask.contains("rcp-antigravity") && ask.contains(&sid), "{ask}");
    write(&c);
    assert_eq!(c.call(), None, "once");
    h.now();
    assert!(h.bridge_cmd(ANTIGRAVITY, &ws, &["checkpoint", "--session", &sid, "--goal", "g"]).0);
    h.minutes_pass("antigravity", "long", 31);
    assert_eq!(c.call(), None, "saved, and nothing changed since");
    // A subagent isn't asked, and its edits aren't its parent's.
    let mut kid = Chat::new(&h, &ws, "kid");
    kid.root = "long".into();
    kid.say("look").unwrap();
    write(&kid);
    h.minutes_pass("antigravity", "kid", 60);
    assert_eq!(kid.call(), None);
    assert_eq!(c.call(), None);
    assert_eq!(h.asked(&sid), 1);
}
