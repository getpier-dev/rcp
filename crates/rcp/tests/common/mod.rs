#![allow(dead_code)]
//! Test harness: runs the real `rcpd` binary in a temp home, drives the real
//! `rcp-claude` hook binary with Claude Code hook payloads.

use rcp_core::client::{Client, ClientError};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const RCPD: &str = env!("CARGO_BIN_EXE_rcpd");
pub const HOOK: &str = env!("CARGO_BIN_EXE_rcp-claude");
pub const CODEX: &str = env!("CARGO_BIN_EXE_rcp-codex");
pub const CURSOR: &str = env!("CARGO_BIN_EXE_rcp-cursor");
pub const ANTIGRAVITY: &str = env!("CARGO_BIN_EXE_rcp-antigravity");
pub const OPENCODE: &str = env!("CARGO_BIN_EXE_rcp-opencode");
pub const CLI: &str = env!("CARGO_BIN_EXE_rcp");

pub struct H {
    pub dir: PathBuf,
    pub home: PathBuf,
    pub clock: PathBuf,
    pub mock: Option<PathBuf>,
    child: Option<Child>,
}

pub fn marker(tag: &str) -> String {
    format!("{tag}-{}", &rcp_core::ids::new_id("m")[2..12])
}

impl H {
    pub fn new() -> H {
        Self::with_mock(false)
    }

    pub fn with_mock(mock: bool) -> H {
        let dir = std::env::temp_dir().join(format!("rcpt-{}", &rcp_core::ids::new_id("x")[2..10]));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = rcp_core::sys::canonicalize(dir).unwrap();
        let home = dir.join("home");
        let clock = dir.join("clock");
        std::fs::write(&clock, "2026-12-01T09:00:00Z").unwrap();
        let mock = mock.then(|| dir.join("mock-pier"));
        let mut h = H { dir, home, clock, mock, child: None };
        h.start();
        h
    }

    pub fn start(&mut self) {
        self.start_env(&[]);
    }

    pub fn start_env(&mut self, env: &[(&str, &str)]) {
        let mut cmd = Command::new(RCPD);
        cmd.arg("--home").arg(&self.home).arg("--fake-clock").arg(&self.clock);
        if let Some(m) = &self.mock {
            cmd.arg("--mock-pier-dir").arg(m);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        self.child = Some(cmd.spawn().expect("spawn rcpd"));
        let t0 = Instant::now();
        loop {
            if let Ok(mut c) = Client::connect(&self.sock(), Duration::from_secs(2)) {
                if c.call("rcp/discover", json!({})).is_ok() {
                    return;
                }
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "rcpd did not come up");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Hard kill (SIGKILL): proves durability does not depend on a clean shutdown.
    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub fn wait_exit(&mut self) -> Option<i32> {
        let mut c = self.child.take()?;
        c.wait().ok().and_then(|s| s.code())
    }

    pub fn restart(&mut self) {
        self.stop();
        self.start();
    }

    pub fn sock(&self) -> PathBuf {
        self.home.join("rcp.sock")
    }

    pub fn set_time(&self, t: &str) {
        std::fs::write(&self.clock, t).unwrap();
    }

    pub fn user(&self) -> Client {
        let tok = std::fs::read_to_string(self.home.join("user.token")).unwrap();
        Client::open(&self.sock(), "test-user", Some(tok.trim()), Duration::from_secs(5)).unwrap()
    }

    pub fn bridge(&self) -> Client {
        Client::open(&self.sock(), "test-bridge", None, Duration::from_secs(5)).unwrap()
    }

    pub fn ws(&self, rel: &str) -> PathBuf {
        let p = self.dir.join(rel);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    pub fn bind(&self, path: &Path) -> String {
        let r = self.user().call("projects/bind", json!({"path": path})).unwrap();
        r["project"]["id"].as_str().unwrap().to_string()
    }

    pub fn remember(&self, pid: &str, text: &str, scope: Value) -> Value {
        let mut u = self.user();
        let d = u.call("memory/propose", json!({"project_id": pid, "kind": "instruction", "text": text, "scope": scope})).unwrap();
        u.call("memory/confirm", json!({"draft_id": d["draft"]["draft_id"]})).unwrap()["memory"].clone()
    }

    pub fn commit_to(&self, pid: &str, text: &str, trigger: Value) -> Value {
        let mut u = self.user();
        let d = u.call("memory/propose", json!({"project_id": pid, "kind": "commitment", "text": text, "trigger": trigger})).unwrap();
        u.call("memory/confirm", json!({"draft_id": d["draft"]["draft_id"]})).unwrap()["memory"].clone()
    }

    /// Run the Claude adapter hook with a payload; returns the injected text, if any.
    pub fn hook(&self, input: Value) -> Option<String> {
        self.hook_env(input, &[])
    }

    pub fn hook_env(&self, input: Value, env: &[(&str, &str)]) -> Option<String> {
        self.hook_bin(HOOK, input, env)
    }

    /// Run an adapter binary's `hook` command and return exactly what it printed.
    pub fn hook_raw(&self, bin: &str, input: &Value, env: &[(&str, &str)]) -> String {
        let mut cmd = Command::new(bin);
        cmd.arg("hook").env("RCP_HOME", &self.home).env_remove("RCP_SOCKET").env_remove("RCP_HANDOFF_REF");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "hook must always exit 0: {:?}", out);
        String::from_utf8(out.stdout).unwrap()
    }

    /// The same for an app whose hooks must always answer with one JSON object.
    pub fn hook_json(&self, bin: &str, input: &Value) -> Value {
        let s = self.hook_raw(bin, input, &[]);
        serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("bad hook output {s}: {e}"))
    }

    /// Run a Claude-style adapter's hook (rcp-claude or rcp-codex); returns the injected text.
    pub fn hook_bin(&self, bin: &str, input: Value, env: &[(&str, &str)]) -> Option<String> {
        let s = self.hook_raw(bin, &input, env);
        if s.trim().is_empty() {
            return None;
        }
        let v: Value = serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("bad hook output {s}: {e}"));
        if v["decision"] == "block" {
            return Some(format!("BLOCK: {}", v["reason"].as_str().unwrap_or("")));
        }
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], input["hook_event_name"]);
        v["hookSpecificOutput"]["additionalContext"].as_str().map(String::from)
    }

    pub fn session_start(&self, ext: &str, cwd: &Path, source: &str) -> Option<String> {
        self.hook(json!({"hook_event_name": "SessionStart", "session_id": ext, "cwd": cwd, "source": source}))
    }

    pub fn prompt(&self, ext: &str, cwd: &Path, prompt: &str) -> Option<String> {
        self.hook(json!({"hook_event_name": "UserPromptSubmit", "session_id": ext, "cwd": cwd, "prompt": prompt}))
    }

    pub fn subagent_start(&self, parent_ext: &str, agent_id: &str, agent_type: &str, cwd: &Path) -> Option<String> {
        self.hook(json!({"hook_event_name": "SubagentStart", "session_id": parent_ext, "agent_id": agent_id, "agent_type": agent_type, "cwd": cwd}))
    }

    /// Run an adapter's bridge command in `cwd`; returns (success, stdout+stderr).
    pub fn bridge_cmd(&self, bin: &str, cwd: &Path, args: &[&str]) -> (bool, String) {
        let o = Command::new(bin).args(args).env("RCP_HOME", &self.home).env_remove("RCP_SOCKET").current_dir(cwd).output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    }

    pub fn kinds(&self, sid: &str) -> Vec<String> {
        let ev = self.bridge().call("events/list", json!({"session_id": sid})).unwrap();
        ev["events"].as_array().unwrap().iter().filter_map(|e| e["kind"].as_str().map(String::from)).collect()
    }

    /// Hooks go by the real clock, so let the runtime do so too, then make what the adapter noted
    /// about a chat this many minutes older.
    pub fn minutes_pass(&self, client: &str, chat: &str, minutes: i64) {
        self.now();
        let f = self.home.join("hooks").join(client).join(format!("{chat}.json"));
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        if let Some(times) = v["recent_edits"].as_array_mut() {
            for t in times { *t = json!(t.as_i64().unwrap() - minutes * 60_000); }
        }
        for k in ["unsaved_since", "edited_at", "asked_at"] {
            if let Some(t) = v[k].as_i64().filter(|t| *t > 0) {
                v[k] = json!(t - minutes * 60_000);
            }
        }
        std::fs::write(&f, v.to_string()).unwrap();
    }

    /// Set the runtime's clock to the real time.
    pub fn now(&self) {
        self.set_time(&rcp_core::time::fmt_time(rcp_core::time::Clock::System.now_ms()));
    }

    /// How often a session was asked for a checkpoint.
    pub fn asked(&self, sid: &str) -> usize {
        self.kinds(sid).iter().filter(|k| *k == "nudge.checkpoint").count()
    }

    pub fn rcp_session(&self, client: &str, ext: &str) -> Value {
        self.bridge().call("sessions/lookup", json!({"client": client, "external_id": ext})).unwrap()["session"].clone()
    }
}

impl Drop for H {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Extract the RCP session id from an injected packet.
pub fn sid_of(text: &str) -> String {
    let i = text.find("session=\"").unwrap() + 9;
    text[i..i + text[i..].find('"').unwrap()].to_string()
}

pub fn err_kind(e: ClientError) -> String {
    match e {
        ClientError::Rpc(r) => r.kind().to_string(),
        other => format!("non-rpc: {other}"),
    }
}
