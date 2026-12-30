mod common;
use common::*;
use serde_json::json;

#[test]
fn event_history_has_a_continuation_after_the_first_page() {
    let h = H::new();
    let pid = h.bind(&h.ws("event-history"));
    let mut client = h.bridge();
    let mut ids = vec![];
    for kind in ["first", "second", "third"] {
        let r = client
            .call(
                "events/record",
                json!({"project_id":pid,"client":"editor","kind":kind}),
            )
            .unwrap();
        ids.push(r["event_id"].clone());
    }
    let first = client
        .call("events/list", json!({"project_id":pid,"limit":2}))
        .unwrap();
    assert_eq!(first["next_after_id"], ids[1]);
    let last = client
        .call(
            "events/list",
            json!({"project_id":pid,"limit":2,"after_id":ids[1]}),
        )
        .unwrap();
    assert_eq!(last["events"].as_array().unwrap().len(), 1);
    assert_eq!(last["events"][0]["id"], ids[2]);
    assert!(last["next_after_id"].is_null());
}

#[test]
fn invalid_event_times_do_not_change_to_now() {
    let h = H::new();
    let pid = h.bind(&h.ws("events"));
    let bad = json!({"project_id":pid,"client":"editor","kind":"turn","occurred_at":"2026-02-30T09:00:00Z"});
    assert_eq!(
        err_kind(h.bridge().call("events/record", bad).unwrap_err()),
        "invalid_params"
    );
}

#[test]
fn an_event_cannot_be_acknowledged_under_a_different_project() {
    let h = H::new();
    let ws = h.ws("session");
    h.bind(&ws);
    let other = h.bind(&h.ws("other"));
    let mut c = h.bridge();
    let s = c
        .call(
            "sessions/register",
            json!({"client":"editor","external_id":"one","cwd":ws}),
        )
        .unwrap();
    let wrong =
        json!({"session_id":s["session"]["id"],"project_id":other,"client":"editor","kind":"turn"});
    assert_eq!(
        err_kind(c.call("events/record", wrong).unwrap_err()),
        "invalid_params"
    );
    assert!(c
        .call(
            "events/record",
            json!({"project_id":"missing","client":"editor","kind":"turn"})
        )
        .is_err());
}

#[test]
fn late_binding_remembers_a_folder_supplied_after_registration() {
    let h = H::new();
    let ws = h.ws("later");
    let mut c = h.bridge();
    let args = json!({"client":"editor","external_id":"one"});
    c.call("sessions/register", args.clone()).unwrap();
    c.call(
        "sessions/register",
        json!({"client":"editor","external_id":"one","cwd":ws}),
    )
    .unwrap();
    let pid = h.bind(&ws);
    assert_eq!(
        c.call("sessions/register", args).unwrap()["session"]["project_id"],
        pid
    );
}

#[test]
fn an_unbound_child_inherits_a_later_parent_binding() {
    let h = H::new();
    let ws = h.ws("family");
    let mut c = h.bridge();
    let args = json!({"client":"editor","external_id":"one","cwd":ws});
    let p = c.call("sessions/register", args.clone()).unwrap();
    let child = c.call("sessions/linkChild",json!({"parent_session_id":p["session"]["id"],"client":"editor","external_id":"two","lineage_source":"editor"})).unwrap();
    let pid = h.bind(&ws);
    c.call("sessions/register", args).unwrap();
    let got = c
        .call("sessions/get", json!({"session_id":child["session"]["id"]}))
        .unwrap();
    assert_eq!(got["session"]["project_id"], pid, "{got}");
}
