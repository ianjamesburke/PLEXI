use super::*;
use crate::cli::pane::{pane_result_read_outcome, PaneResultReadOutcome};
use crate::rpc::SlotReply;

#[test]
fn spawn_pane_with_result_schema_rejects_invalid_writes_synchronously_and_allows_self_correction() {
    let mut h = HostHarness::new();
    h.add_test_pane();

    let schema = serde_json::json!({
        "type": "object",
        "required": ["status", "pr"],
        "properties": {
            "status": { "type": "string", "enum": ["pass", "fail"] },
            "pr": { "type": "integer", "minimum": 1 }
        },
        "additionalProperties": false
    });

    let spawn_resp = crate::testing::reply::expect("result-spawn");
    h.inject_ipc(HostRequest::SpawnPane {
        type_id: "terminal".to_string(),
        layout: Some("split_h".to_string()),
        args: vec!["true".to_string()],
        from_pane_id: None,
        request_id: None,
        response_file: Some(spawn_resp.clone()),
        ephemeral: false,
        cwd: None,
        no_focus: true,
        path: None,
        workspace_root: None,
        target_context: None,
        context_name: None,
        name: Some("worker".to_string()),
        agent: None,
        boot_timeout_secs: None,
        worktree: None,
        result_schema: Some(schema),
    });
    h.run_frames(1);

    let spawn_reply = crate::testing::reply::json(&spawn_resp);
    let pane_id = spawn_reply["pane_id"]
        .as_u64()
        .expect("spawn_pane must return pane_id");

    // 1. Before any write: read returns sidecar .err with `no_result_yet` (exit 2).
    let read_before = crate::testing::reply::expect("result-read-before");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id,
        wait: false,
        timeout_secs: 300.0,
        turn: None,
        response_file: read_before.clone(),
    });
    h.run_frames(1);
    let err_before =
        crate::testing::reply::peek(&format!("{read_before}.err")).expect("read_before .err");
    let err_before_json: serde_json::Value =
        serde_json::from_slice(&err_before).expect("err_before json");
    assert_eq!(
        err_before_json["error_code"].as_str(),
        Some("no_result_yet")
    );
    let outcome_before = pane_result_read_outcome(Ok(SlotReply::Err(err_before)));
    assert_eq!(outcome_before.exit_code(), 2);

    // 2. Agent writes malformed JSON -> rejected synchronously back to the agent.
    let write_malformed = crate::testing::reply::expect("result-write-malformed");
    h.inject_ipc(HostRequest::PaneResultWrite {
        pane_id,
        payload: "{not valid json".to_string(),
        response_file: write_malformed.clone(),
    });
    h.run_frames(1);
    let malformed_reply = crate::testing::reply::json(&write_malformed);
    assert_eq!(malformed_reply["ok"].as_bool(), Some(false));
    assert_eq!(
        malformed_reply["error_code"].as_str(),
        Some("invalid_result")
    );
    assert!(
        malformed_reply["error"]
            .as_str()
            .is_some_and(|s| s.contains("malformed JSON")),
        "expected malformed JSON error, got {malformed_reply}"
    );

    // 3. Agent writes schema-violating JSON (missing required `pr`) -> rejected synchronously.
    let write_invalid = crate::testing::reply::expect("result-write-invalid");
    h.inject_ipc(HostRequest::PaneResultWrite {
        pane_id,
        payload: r#"{"status":"pass"}"#.to_string(),
        response_file: write_invalid.clone(),
    });
    h.run_frames(1);
    let invalid_reply = crate::testing::reply::json(&write_invalid);
    assert_eq!(invalid_reply["ok"].as_bool(), Some(false));
    assert_eq!(invalid_reply["error_code"].as_str(), Some("invalid_result"));
    assert!(
        invalid_reply["error"]
            .as_str()
            .is_some_and(|s| s.contains("missing required property \"pr\"")),
        "expected missing `pr` error, got {invalid_reply}"
    );

    // 4. Reading after a rejected write returns `invalid_result` (exit 1), distinct from `no_result_yet` (exit 2).
    let read_after_invalid = crate::testing::reply::expect("result-read-invalid");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id,
        wait: false,
        timeout_secs: 300.0,
        turn: None,
        response_file: read_after_invalid.clone(),
    });
    h.run_frames(1);
    let err_invalid = crate::testing::reply::peek(&format!("{read_after_invalid}.err"))
        .expect("read_after_invalid .err");
    let err_invalid_json: serde_json::Value =
        serde_json::from_slice(&err_invalid).expect("err_invalid json");
    assert_eq!(
        err_invalid_json["error_code"].as_str(),
        Some("invalid_result")
    );
    let outcome_invalid = pane_result_read_outcome(Ok(SlotReply::Err(err_invalid)));
    assert_eq!(outcome_invalid.exit_code(), 1);

    // 5. Agent self-corrects and writes a schema-valid JSON object -> committed.
    let write_valid = crate::testing::reply::expect("result-write-valid");
    h.inject_ipc(HostRequest::PaneResultWrite {
        pane_id,
        payload: r#"{"status":"pass","pr":42}"#.to_string(),
        response_file: write_valid.clone(),
    });
    h.run_frames(1);
    let valid_reply = crate::testing::reply::json(&write_valid);
    assert_eq!(valid_reply["ok"].as_bool(), Some(true));
    assert_eq!(valid_reply["result"]["status"].as_str(), Some("pass"));
    assert_eq!(valid_reply["result"]["pr"].as_u64(), Some(42));

    // 6. Second write is rejected (`result_already_set`) and does not overwrite.
    let write_second = crate::testing::reply::expect("result-write-second");
    h.inject_ipc(HostRequest::PaneResultWrite {
        pane_id,
        payload: r#"{"status":"fail","pr":99}"#.to_string(),
        response_file: write_second.clone(),
    });
    h.run_frames(1);
    let second_reply = crate::testing::reply::json(&write_second);
    assert_eq!(second_reply["ok"].as_bool(), Some(false));
    assert_eq!(
        second_reply["error_code"].as_str(),
        Some("result_already_set")
    );

    // 7. Reading returns the validated JSON object (exit 0), even after the pane closes.
    h.inject_ipc(HostRequest::ClosePane {
        pane_id,
        response_file: None,
    });
    h.run_frames(1);

    let read_committed = crate::testing::reply::expect("result-read-committed");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id,
        wait: false,
        timeout_secs: 300.0,
        turn: None,
        response_file: read_committed.clone(),
    });
    h.run_frames(1);
    let committed_bytes =
        crate::testing::reply::peek(&read_committed).expect("read_committed data");
    let outcome_committed = pane_result_read_outcome(Ok(SlotReply::Data(committed_bytes)));
    assert_eq!(outcome_committed.exit_code(), 0);
    let PaneResultReadOutcome::Validated { turn, result } = outcome_committed else {
        panic!("expected Validated outcome");
    };
    assert_eq!(turn, 1);
    assert_eq!(result, serde_json::json!({"status": "pass", "pr": 42}));
}

#[test]
fn pane_result_wait_ignores_rejected_writes_and_wakes_when_valid_result_is_committed() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();

    let schema_resp = crate::testing::reply::expect("result-schema-set");
    h.inject_ipc(HostRequest::PaneResultSchemaSet {
        pane_id,
        schema: serde_json::json!({
            "type": "object",
            "required": ["verdict"],
            "properties": {
                "verdict": { "enum": ["PASS", "FAIL"] }
            }
        }),
        response_file: schema_resp.clone(),
    });
    h.run_frames(1);
    let schema_reply = crate::testing::reply::json(&schema_resp);
    assert_eq!(schema_reply["ok"].as_bool(), Some(true));

    // Park a `--wait` reader.
    let wait_resp = crate::testing::reply::expect("result-wait");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id,
        wait: true,
        timeout_secs: 60.0,
        turn: None,
        response_file: wait_resp.clone(),
    });
    h.run_frames(1);
    assert!(
        !crate::testing::reply::answered(&wait_resp)
            && !std::path::Path::new(&format!("{wait_resp}.err")).exists(),
        "wait must remain parked until a valid result is committed"
    );

    // Invalid write is rejected back to the agent; parked wait must NOT fire.
    let bad_write = crate::testing::reply::expect("result-bad-write");
    h.inject_ipc(HostRequest::PaneResultWrite {
        pane_id,
        payload: r#"{"verdict":"MAYBE"}"#.to_string(),
        response_file: bad_write.clone(),
    });
    h.run_frames(1);
    let bad_reply = crate::testing::reply::json(&bad_write);
    assert_eq!(bad_reply["ok"].as_bool(), Some(false));
    assert_eq!(bad_reply["error_code"].as_str(), Some("invalid_result"));
    assert!(
        !crate::testing::reply::answered(&wait_resp)
            && !std::path::Path::new(&format!("{wait_resp}.err")).exists(),
        "parked wait must not wake on a rejected invalid write"
    );

    // Agent self-corrects -> parked wait wakes immediately with the validated JSON object.
    let good_write = crate::testing::reply::expect("result-good-write");
    h.inject_ipc(HostRequest::PaneResultWrite {
        pane_id,
        payload: r#"{"verdict":"PASS"}"#.to_string(),
        response_file: good_write.clone(),
    });
    h.run_frames(1);
    let good_reply = crate::testing::reply::json(&good_write);
    assert_eq!(good_reply["ok"].as_bool(), Some(true));

    let waited_json = crate::testing::reply::json(&wait_resp);
    assert_eq!(
        waited_json,
        serde_json::json!({"turn": 1, "result": {"verdict": "PASS"}})
    );
}

fn agent_done(h: &mut HostHarness, pane_id: u64, result: &str) -> serde_json::Value {
    let reply = crate::testing::reply::expect("turn-done");
    h.inject_ipc(HostRequest::AgentDone {
        pane_id,
        result: Some(result.to_string()),
        summary: None,
        response_file: reply.clone(),
    });
    h.run_frames(1);
    crate::testing::reply::json(&reply)
}

fn read_result(h: &mut HostHarness, pane_id: u64, wait: bool, turn: Option<usize>) -> String {
    let reply = crate::testing::reply::expect("turn-read");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id,
        wait,
        timeout_secs: 60.0,
        turn,
        response_file: reply.clone(),
    });
    h.run_frames(1);
    reply
}

/// A follow-up turn commits its own result; each turn is write-once (stint 2094).
#[test]
fn agent_results_are_write_once_per_turn_and_readable_by_turn() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    crate::testing::agent_submission_tests::hook(&mut h, pane, "working", "UserPromptSubmit");
    assert_eq!(agent_done(&mut h, pane, r#"{"n":1}"#)["ok"], true);
    let same_turn = agent_done(&mut h, pane, r#"{"n":9}"#);
    assert_eq!(same_turn["error_code"], "result_already_set");

    crate::testing::agent_submission_tests::hook(&mut h, pane, "working", "UserPromptSubmit");
    // Started during turn 2, a wait is answered by turn 2, not turn 1.
    let wait = read_result(&mut h, pane, true, None);
    assert!(
        !crate::testing::reply::answered(&wait),
        "a wait during turn 2 must not take turn 1's result"
    );
    let turn_two = agent_done(&mut h, pane, r#"{"n":2}"#);
    assert_eq!(turn_two["ok"], true, "{turn_two}");
    assert_eq!(
        crate::testing::reply::json(&wait),
        serde_json::json!({"turn": 2, "result": {"n": 2}})
    );
    assert_eq!(
        agent_done(&mut h, pane, r#"{"n":9}"#)["error_code"],
        "result_already_set"
    );

    let latest = read_result(&mut h, pane, false, None);
    assert_eq!(
        crate::testing::reply::json(&latest),
        serde_json::json!({"turn": 2, "result": {"n": 2}})
    );
    let first = read_result(&mut h, pane, false, Some(1));
    assert_eq!(
        crate::testing::reply::json(&first),
        serde_json::json!({"turn": 1, "result": {"n": 1}})
    );
    let missing = read_result(&mut h, pane, false, Some(3));
    let err = crate::testing::reply::peek(&format!("{missing}.err")).expect("turn 3 .err");
    let err: serde_json::Value = serde_json::from_slice(&err).unwrap();
    assert_eq!(err["error_code"], "no_result_yet");
}

/// An agent that reports state only through OSC 7501 (Pi) opens turn 2 when it
/// next goes working after a committed result (stint 2094).
#[test]
fn program_status_working_after_a_commit_opens_the_next_turn() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    super::program_status_agent::apply(&mut h, pane, "state=working:app=pi");
    assert_eq!(agent_done(&mut h, pane, r#"{"n":1}"#)["ok"], true);
    assert_eq!(
        agent_done(&mut h, pane, r#"{"n":9}"#)["error_code"],
        "result_already_set"
    );
    // A permission prompt answered mid-turn resumes the same turn.
    super::program_status_agent::apply(&mut h, pane, "state=blocked:kind=permission");
    super::program_status_agent::apply(&mut h, pane, "state=working");
    assert_eq!(
        agent_done(&mut h, pane, r#"{"n":9}"#)["error_code"],
        "result_already_set"
    );
    super::program_status_agent::apply(&mut h, pane, "state=done");
    super::program_status_agent::apply(&mut h, pane, "state=working");
    let turn_two = agent_done(&mut h, pane, r#"{"n":2}"#);
    assert_eq!(turn_two["ok"], true, "{turn_two}");
    assert_eq!(
        agent_done(&mut h, pane, r#"{"n":9}"#)["error_code"],
        "result_already_set"
    );
    let latest = read_result(&mut h, pane, false, None);
    assert_eq!(
        crate::testing::reply::json(&latest),
        serde_json::json!({"turn": 2, "result": {"n": 2}})
    );
}
