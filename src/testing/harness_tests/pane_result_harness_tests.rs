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

fn claude_hook(h: &mut HostHarness, pane: u64, state: &str, event: &str) {
    h.inject_ipc(
        serde_json::from_value(serde_json::json!({
            "type":"set_agent_state","pane_id":pane,"state":state,"agent":"claude","event":event,
        }))
        .unwrap(),
    );
    h.run_frames(1);
}

fn refused(h: &mut HostHarness, pane: u64) {
    let done = agent_done(h, pane, r#"{"n":9}"#);
    assert_eq!(
        done["error_code"], "result_already_set",
        "no prompt reached the agent, so its turn is still the committed one: {done}"
    );
}

fn turn_two(h: &mut HostHarness, pane: u64) {
    let done = agent_done(h, pane, r#"{"n":2}"#);
    assert_eq!(done["ok"], true, "{done}");
    let latest = read_result(h, pane, false, None);
    assert_eq!(
        crate::testing::reply::json(&latest),
        serde_json::json!({"turn": 2, "result": {"n": 2}})
    );
}

/// `pane send --submit` until its Enter is written, before the host confirms it.
fn submit_until_enter(h: &mut HostHarness, pane: u64) {
    super::pane_send_submit_tests::settle_terminal(h, pane);
    super::pane_send_submit_tests::submit(h, pane, "true", None);
    let until = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
    while !h
        .app
        .pending_submits
        .iter()
        .any(|s| s.pane_id == pane && s.confirming())
    {
        assert!(
            std::time::Instant::now() < until,
            "the submit never pressed Enter"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Claude reports Working through PostToolUse after `agent done`; that is
/// busy, not a prompt, so a second done in the same turn is refused (stint 2094).
#[test]
fn working_after_a_commit_is_not_a_new_turn() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    claude_hook(&mut h, pane, "working", "UserPromptSubmit");
    assert_eq!(agent_done(&mut h, pane, r#"{"n":1}"#)["ok"], true);
    claude_hook(&mut h, pane, "working", "PostToolUse");
    refused(&mut h, pane);
}

/// A hookless Pi reports only OSC 7501: going working again is no prompt, but
/// a host submit is (stint 2094).
#[test]
fn osc_agent_opens_its_next_turn_on_a_host_submit() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    super::program_status_agent::apply(&mut h, pane, "state=working:app=pi");
    assert_eq!(agent_done(&mut h, pane, r#"{"n":1}"#)["ok"], true);
    super::program_status_agent::apply(&mut h, pane, "state=done");
    super::program_status_agent::apply(&mut h, pane, "state=working");
    super::program_status_agent::apply(&mut h, pane, "state=done");
    refused(&mut h, pane);
    submit_until_enter(&mut h, pane);
    turn_two(&mut h, pane);
}

/// A finished child's result answers a late wait at once, and reads never
/// open a turn (stint 2094).
#[test]
fn a_late_wait_takes_the_committed_turn_and_reads_change_nothing() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    claude_hook(&mut h, pane, "working", "UserPromptSubmit");
    assert_eq!(agent_done(&mut h, pane, r#"{"n":1}"#)["ok"], true);
    claude_hook(&mut h, pane, "working", "PostToolUse");
    claude_hook(&mut h, pane, "idle", "Stop");
    let wait = read_result(&mut h, pane, true, None);
    assert_eq!(
        crate::testing::reply::json(&wait),
        serde_json::json!({"turn": 1, "result": {"n": 1}})
    );
    read_result(&mut h, pane, false, Some(2));
    read_result(&mut h, pane, false, None);
    refused(&mut h, pane);
}

/// A wait sent right after `pane send --submit` is answered by the new
/// turn, never the previous one (stint 2094).
#[test]
fn a_wait_after_a_submit_takes_the_new_turn() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    claude_hook(&mut h, pane, "working", "UserPromptSubmit");
    assert_eq!(agent_done(&mut h, pane, r#"{"n":1}"#)["ok"], true);
    claude_hook(&mut h, pane, "idle", "Stop");
    submit_until_enter(&mut h, pane);
    let wait = read_result(&mut h, pane, true, None);
    assert!(
        !crate::testing::reply::answered(&wait),
        "a wait after the submit must not take turn 1"
    );
    assert_eq!(agent_done(&mut h, pane, r#"{"n":2}"#)["ok"], true);
    assert_eq!(
        crate::testing::reply::json(&wait),
        serde_json::json!({"turn": 2, "result": {"n": 2}})
    );
}

/// The submit and the prompt hook it causes open one turn, not two (stint 2094).
#[test]
fn a_submit_and_its_prompt_hook_open_one_turn() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    claude_hook(&mut h, pane, "working", "UserPromptSubmit");
    assert_eq!(agent_done(&mut h, pane, r#"{"n":1}"#)["ok"], true);
    claude_hook(&mut h, pane, "idle", "Stop");
    submit_until_enter(&mut h, pane);
    claude_hook(&mut h, pane, "working", "UserPromptSubmit");
    turn_two(&mut h, pane);
    refused(&mut h, pane);
}

/// The person's Enter is a prompt, unless it answers a dialog (stint 2094).
#[test]
fn the_persons_enter_opens_a_turn_unless_the_agent_waits_on_them() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    super::program_status_agent::apply(&mut h, pane, "state=working:app=pi");
    assert_eq!(agent_done(&mut h, pane, r#"{"n":1}"#)["ok"], true);
    super::program_status_agent::apply(&mut h, pane, "state=blocked:kind=permission");
    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    super::program_status_agent::apply(&mut h, pane, "state=working");
    refused(&mut h, pane);
    super::program_status_agent::apply(&mut h, pane, "state=done");
    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    turn_two(&mut h, pane);
}

/// An Assistant prompt opens its turn: a wait during it takes that turn's
/// answer (stint 2094).
#[test]
fn an_assistant_wait_during_a_turn_takes_that_turn() {
    use crate::app::view_trait::ViewCommand;
    let mut h = HostHarness::new();
    let pane = h.add_assistant_pane();
    let push = |h: &mut HostHarness, command: ViewCommand| {
        h.assistant_mut(pane).pending_commands.push(command);
        h.run_frames(1);
    };
    let result = |id: &str, text: &str| ViewCommand::AssistantTurnResult {
        pane_id: None,
        turn_id: id.into(),
        body: serde_json::json!({"text": text}),
    };
    push(&mut h, result("t1", "one"));
    push(
        &mut h,
        ViewCommand::AssistantTurnStarted {
            pane_id: None,
            turn_id: "t2".into(),
        },
    );
    let wait = read_result(&mut h, pane, true, None);
    assert!(
        !crate::testing::reply::answered(&wait),
        "turn 2 is still running"
    );
    push(&mut h, result("t2", "two"));
    let reply = crate::testing::reply::json(&wait);
    assert_eq!(reply["turn"], 2, "{reply}");
    assert_eq!(reply["result"]["text"], "two");
}
