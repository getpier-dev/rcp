//! The runtime at its edges: odd requests, odd files, odd paths.

mod common;
use common::*;
use rcp_core::sys::Stream;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

#[test]
fn an_empty_token_file_does_not_make_everyone_the_user() {
    let mut h = H::new();
    h.stop();
    std::fs::write(h.home.join("user.token"), "").unwrap();
    h.start();
    let mut c = h.bridge();
    for p in [json!({"role": "user"}), json!({"role": "user", "user_token": ""})] {
        assert_eq!(err_kind(c.call("rcp/hello", p).unwrap_err()), "forbidden");
    }
    h.user(); // the new token works
}

#[test]
fn a_line_that_is_no_request_gets_an_answer() {
    let h = H::new();
    let s = Stream::connect(std::path::Path::new(&h.sock())).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut w = s.try_clone().unwrap();
    let mut r = BufReader::new(s);
    for (line, kind) in [(&b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"rcp/discover\"}]\n"[..], "invalid_request"), (b"\"x\"\n", "invalid_request"), (b"\xff\xfe\n", "parse_error")] {
        w.write_all(line).unwrap();
        let mut reply = String::new();
        r.read_line(&mut reply).unwrap();
        let v: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!((&v["id"], v["error"]["data"]["kind"].as_str()), (&Value::Null, Some(kind)));
    }
}

#[test]
fn paths_mean_what_they_mean_to_the_client() {
    let h = H::new();
    assert_eq!(err_kind(h.user().call("projects/bind", json!({"path": "src"})).unwrap_err()), "invalid_params");
    // The CLI runs in one folder, rcpd in another.
    let ws = h.ws("repo");
    let (ok, out) = h.bridge_cmd(CLI, &ws, &["project", "bind", "missing"]);
    assert!(!ok && out.contains("missing"), "{out}");
    // A removed subfolder still belongs to its project.
    let pid = h.bind(&ws);
    let gone = h.ws("repo/worktree");
    std::fs::remove_dir(&gone).unwrap();
    let r = h.bridge().call("projects/resolve", json!({"path": gone})).unwrap();
    assert_eq!(r["project"]["id"], json!(pid));
}

#[test]
fn a_finished_commitment_cannot_be_revised_into_silence() {
    let h = H::new();
    let pid = h.bind(&h.ws("repo"));
    let m = h.commit_to(&pid, "do x", json!({"event": "handoff"}));
    let mut u = h.user();
    let sup = json!({"text": "do y", "supersedes": {"memory_id": m["id"], "base_revision": 1}});
    let draft = u.call("memory/propose", sup.clone()).unwrap();
    u.call("commitments/resolve", json!({"memory_id": m["id"], "revision": 1, "resolution": "completed"})).unwrap();
    assert_eq!(err_kind(u.call("memory/confirm", json!({"draft_id": draft["draft"]["draft_id"]})).unwrap_err()), "conflict");
    assert_eq!(err_kind(u.call("memory/propose", sup).unwrap_err()), "conflict");
}

#[test]
fn the_model_is_told_when_the_runtime_answers_but_cannot_restore() {
    let mut h = H::new();
    let ws = h.ws("repo");
    h.bind(&ws);
    h.stop();
    let db = rusqlite::Connection::open(h.home.join("rcp.db")).unwrap();
    db.execute_batch("DROP TABLE presentations; CREATE TABLE presentations(id INTEGER PRIMARY KEY, memory_id TEXT); ALTER TABLE drafts RENAME COLUMN state TO state_x;").unwrap();
    drop(db);
    h.start();
    let out = h.session_start("s1", &ws, "startup").unwrap_or_default();
    assert!(out.contains("unavailable") && out.contains("NOT restored"), "{out}");
}

#[test]
fn the_budget_counts_characters_not_bytes() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.remember(&pid, &"\u{928}".repeat(1000), json!({"audience": "all"})); // 3000 bytes
    let sid = sid_of(&h.session_start("s1", &ws, "startup").unwrap());
    let r = h.bridge().call("context/recall", json!({"session_id": sid, "event": "turn", "budget_chars": 1500})).unwrap();
    assert_eq!(r["packet"]["instructions"].as_array().unwrap().len(), 1);
}

#[test]
fn many_clients_at_once_lose_nothing() {
    let h = H::new();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    std::thread::scope(|s| {
        for t in 0..8 {
            let (h, ws) = (&h, &ws);
            s.spawn(move || {
                let mut c = h.bridge();
                let r = c.call("sessions/register", json!({"client": "x", "external_id": format!("t{t}"), "cwd": ws})).unwrap();
                for i in 0..20 {
                    c.call("checkpoints/append", json!({"session_id": r["session"]["id"], "event_id": format!("t{t}-{i}"), "goal": "g"})).unwrap();
                }
            });
        }
    });
    let l = h.bridge().call("checkpoints/list", json!({"project_id": pid, "limit": 1000})).unwrap();
    assert_eq!(l["checkpoints"].as_array().unwrap().len(), 160);
}

#[test]
fn malformed_frames_get_a_reply_without_losing_the_next_request() {
    let h = H::new();
    let s = Stream::connect(std::path::Path::new(&h.sock())).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut w = s.try_clone().unwrap();
    let mut r = BufReader::new(s);
    for bad in [
        json!({"jsonrpc":"2.0","id":[],"method":"clock/now"}),
        json!({"jsonrpc":"1.0","method":"clock/now"}),
        json!({"jsonrpc":"2.0","id":true,"method":"clock/now"}),
    ] {
        writeln!(w, "{bad}").unwrap();
        writeln!(w, "{}", json!({"jsonrpc":"2.0","method":"clock/now"})).unwrap();
        writeln!(w, "{}", json!({"jsonrpc":"2.0","id":"ok","method":"clock/now"})).unwrap();
        for expected in [Value::Null,json!("ok")] {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["id"], expected);
            if expected.is_null() { assert_eq!(v["error"]["code"], -32600); }
        }
    }
}

#[test]
fn parameterless_methods_do_not_accept_scalar_params() {
    let h = H::new();
    assert_eq!(err_kind(h.bridge().call("clock/now", json!(true)).unwrap_err()), "invalid_params");
}
