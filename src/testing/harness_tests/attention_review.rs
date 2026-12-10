use super::*;
use crate::broker::gate::PermissionMonitor;

#[test]
fn needs_you_api_ask_answer_reconcile_and_complete_round_trip_through_host() {
    let mut h = HostHarness::new();
    h.run_frames(2);
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let grants_before = monitor.grant_store().records().len();

    let ask_file = crate::testing::reply::expect("test-ny-ask");
    h.app.handle_needs_you_api(
        "ask",
        &serde_json::json!({
            "summary": "Pick crop preset for intro",
            "resource": "intro",
            "choices": ["16:9", "9:16", "1:1"],
            "allow_free_text": false,
            "preview_refs": ["clip:intro@0..3000ms"],
            "correlation_id": "corr-host-1",
            "operation_id": "op-host-1",
            "session_id": "sess-pi-host",
            "expected_revision": "rev-1",
        }),
        &crate::broker::caller::RequestOrigin::HostSystem,
        &ask_file,
    );
    let ask_val: serde_json::Value =
        serde_json::from_str(&crate::testing::reply::read_to_string(&ask_file).unwrap()).unwrap();
    assert_eq!(ask_val["ok"], true, "{ask_val}");
    let qid = ask_val["id"].as_str().unwrap().to_string();
    assert!(ask_val.get("ui_token").is_none(), "{ask_val}");

    // The API never answers: the question stays open for the desktop.
    let forged_file = crate::testing::reply::expect("test-ny-forged");
    h.app.handle_needs_you_api(
        "answer",
        &serde_json::json!({
            "id": qid,
            "answer": "9:16",
        }),
        &crate::broker::caller::RequestOrigin::HostSystem,
        &forged_file,
    );
    let forged_val: serde_json::Value =
        serde_json::from_str(&crate::testing::reply::read_to_string(&forged_file).unwrap())
            .unwrap();
    assert_eq!(forged_val["ok"], false, "{forged_val}");
    assert_eq!(forged_val["error_code"], "approval_required");
    assert!(monitor
        .host_records()
        .question(&qid)
        .unwrap()
        .resolution
        .is_none());

    // The desktop answer settles the question without minting a grant
    monitor
        .answer_needs_you_decided(
            crate::broker::consent::DecisionEvidence::for_test(&qid, "9:16"),
            &qid,
            "9:16",
        )
        .unwrap();
    assert_eq!(
        monitor
            .host_records()
            .question(&qid)
            .unwrap()
            .answer
            .as_deref(),
        Some("9:16")
    );
    assert_eq!(monitor.grant_store().records().len(), grants_before);

    // Complete continuation and reconcile by session_id
    let comp_file = crate::testing::reply::expect("test-ny-comp");
    h.app.handle_needs_you_api(
        "complete",
        &serde_json::json!({
            "id": "corr-host-1",
            "state": "completed",
            "receipt": r#"{"ok":true,"clip_id":"intro","revision_after":"rev-2"}"#,
        }),
        &crate::broker::caller::RequestOrigin::HostSystem,
        &comp_file,
    );
    let comp_val: serde_json::Value =
        serde_json::from_str(&crate::testing::reply::read_to_string(&comp_file).unwrap()).unwrap();
    assert_eq!(comp_val["ok"], true, "{comp_val}");
    assert_eq!(comp_val["continuation"]["state"], "completed");

    let rec_file = crate::testing::reply::expect("test-ny-rec");
    h.app.handle_needs_you_api(
        "reconcile",
        &serde_json::json!({
            "session_id": "sess-pi-host",
        }),
        &crate::broker::caller::RequestOrigin::HostSystem,
        &rec_file,
    );
    let rec_val: serde_json::Value =
        serde_json::from_str(&crate::testing::reply::read_to_string(&rec_file).unwrap()).unwrap();
    assert_eq!(rec_val["ok"], true, "{rec_val}");
    assert_eq!(rec_val["continuations"].as_array().unwrap().len(), 1);
    assert_eq!(
        rec_val["continuations"][0]["answer"],
        serde_json::json!("9:16")
    );
}
