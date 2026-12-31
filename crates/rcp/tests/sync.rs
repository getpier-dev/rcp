// Exercise a real daemon against a stalled loopback listener, never a live account.
mod common;
use common::H;
use rcp_core::sink::{Delivery, MockPier, PierConfig, PierHttp, Sink};
use rcp_core::store::{Role, Store};
use rcp_core::time::Clock;
use serde_json::json;
use std::net::TcpListener;
use std::path::Path;
use std::time::Duration;

fn stalled() -> (H, TcpListener, String, String) {
    let h = H::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    PierConfig {
        url: format!("http://{}", listener.local_addr().unwrap()),
        key: "fixture".into(),
        ..Default::default()
    }
    .save(&h.home)
    .unwrap();
    let ws = h.ws("repo");
    let pid = h.bind(&ws);
    h.user()
        .call("projects/setSync", json!({"project_id":pid,"sink":"pier","enabled":true}))
        .unwrap();
    let session = h
        .bridge()
        .call(
            "sessions/register",
            json!({"client":"claude-code","external_id":"s","cwd":ws}),
        )
        .unwrap();
    let sid = session["session"]["id"].as_str().unwrap().to_owned();
    h.bridge()
        .call(
            "checkpoints/append",
            json!({"session_id":sid,"event_id":"first","goal":"local-progress"}),
        )
        .unwrap();
    (h, listener, pid, sid)
}

#[test]
fn timed_out_pull_still_recalls_local_work() {
    let (h, _listener, _, _) = stalled();
    let start = json!({"hook_event_name":"SessionStart","session_id":"s","cwd":h.ws("repo")});
    let packet = h.hook_env(start, &[("RCP_CLAUDE_TIMEOUT_MS", "250")]);
    assert!(packet.unwrap_or_default().contains("local-progress"));
}

#[test]
fn timed_out_flush_still_checks_for_a_reminder() {
    let (h, _listener, _, sid) = stalled();
    h.bridge()
        .call(
            "events/record",
            json!({"session_id":sid,"client":"claude-code","kind":"turn"}),
        )
        .unwrap();
    let stop = json!({"hook_event_name":"Stop","session_id":"s","cwd":h.ws("repo")});
    let output = h.hook_env(stop, &[("RCP_CLAUDE_TIMEOUT_MS", "250"), ("RCP_CLAUDE_NUDGE_TURNS", "1")]);
    assert!(output.unwrap_or_default().starts_with("BLOCK:"));
}

#[test]
fn concurrent_flush_skips_busy_rows_and_failure_releases_them() {
    let (h, listener, pid, _) = stalled();
    listener.set_nonblocking(true).unwrap();
    let mut client = h.bridge();
    let first = std::thread::spawn(move || client.call("sync/flush", json!({})).unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let stream = loop {
        if let Ok((s, _)) = listener.accept() {
            break s;
        }
        assert!(std::time::Instant::now() < deadline, "first delivery never started");
        std::thread::sleep(Duration::from_millis(5));
    };
    let second = h.bridge().call("sync/flush", json!({"project_id":pid})).unwrap();
    assert_eq!(second["delivered"], 0);
    assert!(listener.accept().is_err());
    drop(stream);
    drop(listener);
    assert_eq!(first.join().unwrap()["failed"], 1);
    assert_eq!(h.bridge().call("sync/flush", json!({})).unwrap()["failed"], 1);
}

#[test]
fn failed_batch_yields_to_new_work_and_receipts_are_monotonic() {
    let h = H::with_mock(true);
    let sink = Sink::Mock(MockPier::new(h.mock.clone().unwrap()).unwrap());
    let mut db = Store::open(Path::new(":memory:"), Clock::System, Some(sink)).unwrap();
    let ws = h.ws("repo");
    let pid = db.handle("projects/bind", json!({"path":ws}), Role::User).unwrap()["project"]["id"].clone();
    db.handle(
        "projects/setSync",
        json!({"project_id":pid,"sink":"pier","enabled":true}),
        Role::User,
    )
    .unwrap();
    let sid = db
        .handle(
            "sessions/register",
            json!({"client":"test","external_id":"s","cwd":ws}),
            Role::Bridge,
        )
        .unwrap()["session"]["id"]
        .clone();
    for i in 0..51 {
        db.handle(
            "checkpoints/append",
            json!({"session_id":sid,"event_id":format!("c{i}"),"goal":"test"}),
            Role::Bridge,
        )
        .unwrap();
    }
    let (_, immediate) = db.flush_plan(json!({"project_id":pid,"checkpoint_id":"c50"})).unwrap().unwrap();
    assert_eq!(immediate.len(), 1);
    assert_eq!(immediate[0].0, "c50");
    let (_, wrong) = db.flush_plan(json!({"project_id":"other","checkpoint_id":"c50"})).unwrap().unwrap();
    assert!(wrong.is_empty());
    let (_, batch) = db.flush_plan(json!({})).unwrap().unwrap();
    assert_eq!(batch.len(), 50);
    db.flush_record(
        "mock",
        batch.into_iter().map(|(id, _, _)| (id, Err("offline".into()))).collect(),
    )
    .unwrap();
    let (_, retry) = db.flush_plan(json!({})).unwrap().unwrap();
    assert_eq!(retry[0].0, "c50");
    db.flush_record("mock", vec![("c50".into(), Ok(Delivery::Accepted("saved".into())))])
        .unwrap();
    let late = db.flush_record("mock", vec![("c50".into(), Err("late failure".into()))])
        .unwrap();
    assert_eq!(late["failed"], 0);
    let cp = db
        .handle("checkpoints/get", json!({"checkpoint_id":"c50"}), Role::Bridge)
        .unwrap();
    assert_eq!(cp["checkpoint"]["sync"]["pier"]["receipt"], "saved");
}

#[test]
fn immediate_checkpoint_bypasses_a_full_backlog_without_losing_retries() {
    let h = H::with_mock(true);
    let ws = h.ws("backlog");
    let pid = h.bind(&ws);
    let project = json!({"project_id":pid});
    h.user().call("projects/setSync", json!({"project_id":pid,"sink":"pier","enabled":true})).unwrap();
    let mut bridge = h.bridge();
    let session = bridge.call(
        "sessions/register",
        json!({"client":"claude-code","external_id":"backlog","cwd":ws}),
    ).unwrap();
    let sid = session["session"]["id"].as_str().unwrap();
    for i in 0..50 {
        bridge.call("checkpoints/append", json!({
            "session_id":sid, "event_id":format!("older-{i}"), "goal":"older work"
        })).unwrap();
    }
    let output = std::process::Command::new(common::HOOK)
        .args(["checkpoint", "--session", sid, "--goal", "current"])
        .env("RCP_HOME", &h.home)
        .current_dir(&ws)
        .output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Pier: confirmed"), "{output:?}");
    let status = bridge.call("sync/status", project.clone()).unwrap();
    assert_eq!(status["confirmed"], 1);
    assert_eq!(status["pending"], 50);
    let bulk = bridge.call("sync/flush", project.clone()).unwrap();
    assert_eq!(bulk["delivered"], 50);
    assert_eq!(bridge.call("sync/status", project).unwrap()["pending"], 0);
}

#[test]
fn every_pier_request_names_this_version() {
    use std::io::{Read, Write};
    let (_h, listener, _, _) = stalled();
    let cfg = PierConfig { url: format!("http://{}", listener.local_addr().unwrap()), key: "fixture".into(), ..Default::default() };
    let want = format!("x-pier-client: rcp/{}\r\n", env!("CARGO_PKG_VERSION"));
    let server = std::thread::spawn(move || {
        // The daemon may be calling too: every request it sees has to carry the header.
        let mut seen = 0;
        while seen < 2 {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = vec![0; 8192];
            let n = s.read(&mut buf).unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            assert!(head.contains(&want), "missing in {head}");
            if head.starts_with("get ") {
                seen += 1;
            }
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        }
    });
    let pier = PierHttp::new(cfg);
    pier.whoami().unwrap();
    pier.pull("demo").unwrap();
    server.join().unwrap();
}

fn snapshot_fixture() -> (Store,String,String) {
    let mut db=Store::open(Path::new(":memory:"),Clock::System,None).unwrap();
    let ws=std::env::current_dir().unwrap();
    let pid=db.handle("projects/bind",json!({"path":ws}),Role::User).unwrap()["project"]["id"].as_str().unwrap().to_string();
    db.handle("projects/setSync", json!({"project_id":pid,"sink":"pier","enabled":true}),Role::User).unwrap();
    let sid=db.handle("sessions/register",json!({"client":"editor","external_id":"a","cwd":ws}),Role::Bridge).unwrap()["session"]["id"].as_str().unwrap().to_string();
    (db,pid,sid)
}

#[test]
fn remembered_truncation_survives_a_larger_recall_budget() {
    let (mut db,pid,sid)=snapshot_fixture();
    db.pull_record(&pid,Ok(Some("x".repeat(20000)))).unwrap();
    let r=db.handle("context/recall",json!({"session_id":sid,"event":"turn","budget_chars":30000}),Role::Bridge).unwrap();
    assert_eq!(r["packet"]["pier"]["truncated"],true);
    assert_eq!(r["packet"]["complete"],false);
}

#[test]
fn blank_pull_keeps_the_last_good_shared_context() {
    let (mut db,pid,sid)=snapshot_fixture();
    db.pull_record(&pid,Ok(Some("useful".into()))).unwrap();
    db.pull_record(&pid,Ok(Some("  ".into()))).unwrap();
    let r=db.handle("context/recall",json!({"session_id":sid,"event":"turn"}),Role::Bridge).unwrap();
    assert_eq!(r["packet"]["pier"]["text"],"useful");
}
