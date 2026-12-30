mod common;
use common::*;
use rcp_core::sink::{PierConfig, PierHttp, Target};
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

#[test]
fn a_status_without_a_receipt_does_not_confirm_delivery() {
    for reply in [
        json!({"status":"saved"}),
        json!({"status":"unchanged","receipt":""}),
        json!({"status":"stale","receipt":"  "}),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut r = BufReader::new(&stream);
            let mut size = 0;
            for line in r.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    size = n.trim().parse().unwrap();
                }
            }
            r.read_exact(&mut vec![0; size]).unwrap();
            let body = reply.to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        });
        let p = PierHttp::new(PierConfig {
            url,
            key: "fixture".into(),
            projects: Default::default(),
        });
        let outcome = p.deliver(
            "event",
            &Target {
                project: "local".into(),
                client: "editor".into(),
            },
            &json!({"session_id":"ses_local","goal":"test","revision":1}),
        );
        server.join().unwrap();
        assert!(outcome.is_err_and(|e| e.contains("receipt")));
    }
}

#[test]
fn empty_progress_does_not_replace_a_useful_checkpoint() {
    let h = H::new();
    let ws = h.ws("work");
    h.bind(&ws);
    let mut c = h.bridge();
    let s = c
        .call(
            "sessions/register",
            json!({"external_id":"s","client":"editor","cwd":ws}),
        )
        .unwrap();
    let sid = &s["session"]["id"];
    c.call(
        "checkpoints/append",
        json!({"event_id":"first","session_id":sid,"goal":"keep this"}),
    )
    .unwrap();
    let r = c.call(
        "checkpoints/append",
        json!({"event_id":"empty","session_id":sid,"verified":[],"next":[]}),
    );
    assert_eq!(err_kind(r.unwrap_err()), "invalid_params");
    assert_eq!(
        c.call("sessions/get", json!({"session_id":sid})).unwrap()["session"]["checkpoint_count"],
        1
    );
}

#[test]
fn session_history_respects_a_project_filter() {
    let h = H::new();
    let ws = h.ws("project");
    h.bind(&ws);
    let other = h.bind(&h.ws("other"));
    let mut c = h.bridge();
    let sid = c
        .call(
            "sessions/register",
            json!({"external_id":"s","client":"editor","cwd":ws}),
        )
        .unwrap()["session"]["id"]
        .clone();
    c.call(
        "checkpoints/append",
        json!({"session_id":sid,"event_id":"first","goal":"work"}),
    )
    .unwrap();
    let r = c
        .call(
            "checkpoints/list",
            json!({"session_id":sid,"project_id":other}),
        )
        .unwrap();
    assert_eq!(r["checkpoints"], json!([]));
}

#[test]
fn recovered_work_does_not_default_to_an_agent_report() {
    let h = H::new();
    let ws = h.ws("work");
    h.bind(&ws);
    let mut c = h.bridge();
    let sid = c
        .call(
            "sessions/register",
            json!({"external_id":"s","client":"editor","cwd":ws}),
        )
        .unwrap()["session"]["id"]
        .clone();
    let r = c.call("checkpoints/append", json!({"session_id":sid,"event_id":"recovery","unverified":[{"text":"work"}],"recovered":{"through":"2026-01-01T00:00:00Z","reason":"work"}})).unwrap();
    assert_eq!(
        r["checkpoint"]["unverified"][0]["source"],
        "runtime_observed"
    );
}

#[test]
fn recovery_rejects_unknown_reasons_and_blank_paths() {
    let h = H::new();
    let ws = h.ws("work");
    h.bind(&ws);
    let mut c = h.bridge();
    let sid = c
        .call(
            "sessions/register",
            json!({"external_id":"s","client":"editor","cwd":ws}),
        )
        .unwrap()["session"]["id"]
        .clone();
    let mut bad = vec![];
    for (id, reason, files) in [("reason", "mystery", vec![]), ("path", "work", vec!["  "])] {
        if c.call("checkpoints/append", json!({"session_id":sid,"event_id":id,"unverified":[{"text":"work"}],"recovered":{"through":"2026-01-01T00:00:00Z","reason":reason,"files":files}})).is_ok() {
            bad.push(id);
        }
    }
    assert!(bad.is_empty(), "accepted {bad:?}");
}
