mod common;
use common::H;
use serde_json::json;

#[test]
fn unsaved_respects_project_and_exclusion() {
    let h = H::new();
    let ws = h.ws("alpha");
    h.bind(&ws);
    let other = h.bind(&h.ws("beta"));
    let mut c = h.bridge();
    let sid = c
        .call(
            "sessions/register",
            json!({"client":"editor","external_id":"a","cwd":ws}),
        )
        .unwrap()["session"]["id"]
        .clone();
    for args in [
        json!({"session_id":sid,"project_id":other}),
        json!({"session_id":sid,"except":sid}),
    ] {
        assert_eq!(
            c.call("sessions/unsaved", args).unwrap()["sessions"],
            json!([])
        );
    }
}

#[test]
fn broken_event_details_cannot_block_recovery() {
    let h = H::new();
    let ws = h.ws("alpha");
    h.bind(&ws);
    let mut c = h.bridge();
    let sid = c
        .call(
            "sessions/register",
            json!({"client":"editor","external_id":"a","cwd":ws}),
        )
        .unwrap()["session"]["id"]
        .clone();
    for (kind, detail) in [
        ("turn", json!({"log":"first"})),
        ("turn", json!({"log":27})),
        ("recover.looked", json!({"bytes":"bad"})),
    ] {
        let _ = c.call(
            "events/record",
            json!({"client":"editor","session_id":sid,"kind":kind,"detail":detail}),
        );
    }
    let result = c
        .call("sessions/unsaved", json!({"session_id":sid}))
        .unwrap();
    assert_eq!(result["sessions"][0]["log"], "first");
}

#[test]
fn a_new_log_does_not_inherit_the_old_byte_count() {
    let h = H::new();
    let ws = h.ws("alpha");
    h.bind(&ws);
    let mut c = h.bridge();
    let sid = c
        .call(
            "sessions/register",
            json!({"client":"editor","external_id":"a","cwd":ws}),
        )
        .unwrap()["session"]["id"]
        .clone();
    for (kind, detail) in [
        ("turn", json!({"log":"first"})),
        ("recover.looked", json!({"bytes":10})),
        ("turn", json!({"log":"second"})),
    ] {
        c.call(
            "events/record",
            json!({"client":"editor","session_id":sid,"kind":kind,"detail":detail}),
        )
        .unwrap();
    }
    let result = c
        .call("sessions/unsaved", json!({"session_id":sid}))
        .unwrap();
    assert_eq!(result["sessions"][0]["looked_bytes"], json!(null));
}

#[test]
fn child_sessions_need_a_client_identity() {
    let h = H::new();
    let mut c = h.bridge();
    let sid = c
        .call(
            "sessions/register",
            json!({"client":"editor","external_id":"a"}),
        )
        .unwrap()["session"]["id"]
        .clone();
    assert!(c.call("sessions/linkChild",json!({"parent_session_id":sid,"client":"","external_id":"child","lineage_source":"editor"})).is_err());
}

#[test]
fn reject_unreachable_session_memory_and_blank_delegation() {
    let h = H::new();
    let first = h.bind(&h.ws("first"));
    let ws = h.ws("second");
    h.bind(&ws);
    let mut c = h.bridge();
    let sid = c
        .call(
            "sessions/register",
            json!({"client":"editor","external_id":"other","cwd":ws}),
        )
        .unwrap()["session"]["id"]
        .clone();
    let mut accepted = vec![];
    for scope in [
        json!({"audience":"session","session_id":sid}),
        json!({"audience":"session","session_id":"unknown"}),
        json!({"audience":"delegated","agent_type":" "}),
    ] {
        if c.call(
            "memory/propose",
            json!({"project_id":first,"text":"Rule","scope":scope}),
        )
        .is_ok()
        {
            accepted.push(scope);
        }
    }
    assert!(accepted.is_empty(), "{accepted:?}");
}

#[test]
fn whitespace_is_not_a_recorded_reason() {
    let h = H::new();
    let ws = h.ws("why");
    h.bind(&ws);
    let mut c = h.bridge();
    let sid = c
        .call(
            "sessions/register",
            json!({"client":"editor","external_id":"why","cwd":ws}),
        )
        .unwrap()["session"]["id"]
        .clone();
    c.call("checkpoints/append",json!({"session_id":sid,"event_id":"why","decisions":[{"text":"use sqlite","why":"  "}],"tried":[{"text":"other","why_ruled_out":""}]})).unwrap();
    let p = c
        .call("context/recall", json!({"session_id":sid,"event":"turn"}))
        .unwrap();
    assert_eq!(
        p["packet"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|g| g["kind"] == "missing_reason")
            .count(),
        2
    );
}
