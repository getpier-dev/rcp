mod common;
use common::H;
use serde_json::json;

#[test]
fn five_minute_clock_survives_restart_and_coalesces_missed_ticks() {
    let mut h = H::new();
    let ws = h.ws("project");
    let pid = h.bind(&ws);
    let other = h.bind(&h.ws("other"));
    h.set_time("2026-01-01T12:00:00Z");
    let mut c = h.bridge();
    assert_eq!(
        c.call("clock/now", json!({})).unwrap()["now"],
        "2026-01-01T12:00:00.000Z"
    );
    for seconds in [0, -1, 31536001] {
        assert!(c
            .call(
                "clock/every",
                json!({"project_id":pid,"every_seconds":seconds,"task":"test"})
            )
            .is_err());
    }
    let timer = c
        .call(
            "clock/every",
            json!({"project_id":pid,"every_seconds":300,"task":"Check job progress"}),
        )
        .unwrap();
    let args = json!({"project_id":pid});
    h.restart();
    let mut c = h.bridge();
    h.set_time("2026-01-01T12:04:59Z");
    assert_eq!(c.call("clock/take", args.clone()).unwrap()["wait_ms"], 1000);
    h.set_time("2026-01-01T12:05:00Z");
    assert_eq!(
        c.call("clock/cancel", json!({"project_id":other,"id":timer["id"]}))
            .unwrap()["cancelled"],
        false
    );
    assert!(h
        .session_start("s", &ws, "startup")
        .unwrap()
        .contains("Check job progress"));
    assert_eq!(
        c.call("clock/take", args.clone()).unwrap()["tasks"],
        json!([])
    );
    h.set_time("2026-01-01T12:21:00Z");
    assert!(h
        .prompt("s", &ws, "hello")
        .unwrap()
        .contains("Check job progress"));
    let list = c.call("clock/list", args.clone()).unwrap();
    assert_eq!(list["tasks"][0]["due_at"], "2026-01-01T12:25:00.000Z");
    assert_eq!(
        c.call("clock/cancel", json!({"project_id":pid,"id":timer["id"]}))
            .unwrap()["cancelled"],
        true
    );
    assert_eq!(c.call("clock/list", args).unwrap()["tasks"], json!([]));
}

#[test]
fn timer_refuses_a_due_date_outside_the_wire_format() {
    let h = H::new();
    let pid = h.bind(&h.ws("project"));
    let mut c = h.bridge();
    h.set_time("9999-12-31T23:59:59Z");
    assert!(c
        .call(
            "clock/every",
            json!({"project_id":pid,"every_seconds":1,"task":"tick"})
        )
        .is_err());
}

#[test]
fn a_large_forward_jump_preserves_the_timer_on_error() {
    let mut h = H::new();
    let pid = h.bind(&h.ws("range"));
    h.set_time("1969-12-31T23:59:00Z");
    let mut c = h.bridge();
    let args = json!({"project_id":pid});
    c.call(
        "clock/every",
        json!({"project_id":pid,"every_seconds":1,"task":"tick"}),
    )
    .unwrap();
    h.set_time(&i64::MAX.to_string());
    assert!(c.call("clock/now", json!({})).is_err());
    assert!(c.call("clock/take", args.clone()).is_err());
    h.set_time("1970-01-01T00:00:00Z");
    h.restart();
    let mut c = h.bridge();
    let got = c.call("clock/take", args).unwrap();
    assert_eq!(got["tasks"][0]["task"], "tick");
    assert_eq!(got["wait_ms"], 1000);
}

#[test]
fn final_valid_tick_does_not_block_other_tasks() {
    let h = H::new();
    let pid = h.bind(&h.ws("last"));
    let mut c = h.bridge();
    h.set_time("9999-12-31T23:59:50Z");
    for n in [1, 8] {
        c.call(
            "clock/every",
            json!({"project_id":pid,"every_seconds":n,"task":"tick"}),
        )
        .unwrap();
    }
    h.set_time("9999-12-31T23:59:58Z");
    let args = json!({"project_id":pid});
    let got = c.call("clock/take", args.clone()).unwrap();
    assert_eq!(got["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(got["wait_ms"], 1000);
    assert_eq!(
        c.call("clock/list", args).unwrap()["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn refuse_handoffs_with_unreadable_expiry() {
    let h = H::new();
    let path = h.ws("expiry");
    h.bind(&path);
    let mut c = h.bridge();
    let session = c
        .call(
            "sessions/register",
            json!({"client":"editor","external_id":"expiry","cwd":path}),
        )
        .unwrap();
    h.set_time("9999-12-31T23:59:45Z");
    assert!(c
        .call(
            "handoffs/create",
            json!({"session_id":session["session"]["id"],"ttl_seconds":60})
        )
        .is_err());
}
