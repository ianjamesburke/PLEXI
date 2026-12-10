use super::*;

#[test]
fn pane_slots_write_read_list_delete() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let write_file = crate::testing::reply::expect("slot-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b"hello".to_vec(),
        append: false,
        replace: false,
        response_file: write_file.clone(),
    });
    h.run_frames(1);
    let write = crate::testing::reply::json(&write_file);
    assert_eq!(write["ok"].as_bool(), Some(true));

    let append_file = crate::testing::reply::expect("slot-append");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b" world".to_vec(),
        append: true,
        replace: false,
        response_file: append_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&append_file)["ok"].as_bool(),
        Some(true)
    );

    let read_file = crate::testing::reply::expect("slot-read");
    h.inject_ipc(HostRequest::SlotRead {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        response_file: read_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::peek(&read_file).expect("read response"),
        b"hello world"
    );

    let list_file = crate::testing::reply::expect("slot-list");
    h.inject_ipc(HostRequest::SlotList {
        pane_id: pane,
        response_file: list_file.clone(),
    });
    h.run_frames(1);
    let list = crate::testing::reply::json(&list_file);
    let entries = list.as_array().expect("slot list must be an array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "artifact");
    assert_eq!(entries[0]["size"], 11);

    let delete_file = crate::testing::reply::expect("slot-delete");
    h.inject_ipc(HostRequest::SlotDelete {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        response_file: delete_file.clone(),
    });
    h.run_frames(1);
    let deleted = crate::testing::reply::json(&delete_file);
    assert_eq!(deleted["ok"].as_bool(), Some(true));
    assert_eq!(deleted["removed"].as_bool(), Some(true));
}

#[test]
fn pane_slot_read_preserves_error_like_json_content() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();
    let raw_json = br#"{"ok":false,"error":"stored artifact"}"#;

    let write_file = crate::testing::reply::expect("slot-json-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: raw_json.to_vec(),
        append: false,
        replace: false,
        response_file: write_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&write_file)["ok"].as_bool(),
        Some(true)
    );

    let read_file = crate::testing::reply::expect("slot-json-read");
    h.inject_ipc(HostRequest::SlotRead {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        response_file: read_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::peek(&read_file).expect("read response"),
        raw_json
    );
    assert!(
        !crate::testing::reply::answered(&format!("{read_file}.err")),
        "successful raw reads must not write the error sidecar"
    );
}

/// Seed a slot with `content`, asserting the write succeeded.
fn seed_slot(
    h: &mut HostHarness,
    pane: plexi_host_model::model::PaneId,
    slot_name: &str,
    content: &[u8],
    replace: bool,
) {
    let write_file = crate::testing::reply::expect("slot-seed");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: slot_name.to_string(),
        content: content.to_vec(),
        append: false,
        replace,
        response_file: write_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&write_file)["ok"].as_bool(),
        Some(true),
        "seed write for slot {slot_name:?} must succeed"
    );
}

#[test]
fn slot_wait_returns_immediately_when_value_already_matches() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();
    seed_slot(&mut h, pane, "status", b"done: ok", false);

    let wait_file = crate::testing::reply::expect("slot-wait-level");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: pane,
        slot_name: "status".to_string(),
        pattern: "^done".to_string(),
        timeout_secs: 60.0,
        response_file: wait_file.clone(),
    });
    h.run_frames(1);

    assert_eq!(
        crate::testing::reply::peek(&wait_file).expect("wait response"),
        b"done: ok",
        "a slot already matching at call time must answer on the registering frame"
    );
    assert!(!crate::testing::reply::answered(&format!(
        "{wait_file}.err"
    )));
}

#[test]
fn slot_wait_ignores_non_matching_write_then_completes_on_match() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();
    seed_slot(&mut h, pane, "status", b"running", false);

    let wait_file = crate::testing::reply::expect("slot-wait-edge");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: pane,
        slot_name: "status".to_string(),
        pattern: r"^done:\s*(ok|fail)$".to_string(),
        timeout_secs: 60.0,
        response_file: wait_file.clone(),
    });
    h.run_frames(1);
    assert!(
        !crate::testing::reply::answered(&wait_file),
        "a non-matching current value must park the waiter"
    );

    seed_slot(&mut h, pane, "status", b"still running", true);
    h.run_frames(1);
    assert!(
        !crate::testing::reply::answered(&wait_file),
        "a non-matching write must not complete the waiter"
    );

    seed_slot(&mut h, pane, "status", b"done: fail", true);
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::peek(&wait_file).expect("wait response"),
        b"done: fail",
        "the matching write must deliver the raw slot bytes"
    );
}

#[test]
fn slot_wait_completes_while_window_hidden() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let wait_file = crate::testing::reply::expect("slot-wait-hidden");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: pane,
        slot_name: "status".to_string(),
        pattern: "ready".to_string(),
        timeout_secs: 60.0,
        response_file: wait_file.clone(),
    });
    h.run_hidden_frames(1);

    let write_file = crate::testing::reply::expect("slot-wait-hidden-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "status".to_string(),
        content: b"ready".to_vec(),
        append: false,
        replace: false,
        response_file: write_file.clone(),
    });
    h.run_hidden_frames(1);

    assert_eq!(
        crate::testing::reply::json(&write_file)["ok"].as_bool(),
        Some(true)
    );
    assert_eq!(
        crate::testing::reply::peek(&wait_file).expect("wait response"),
        b"ready",
        "slot waits must be registered and completed from App::logic, which is \
         the only pass an occluded host runs"
    );
}

#[test]
fn slot_wait_times_out_with_typed_timeout_reply() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let wait_file = crate::testing::reply::expect("slot-wait-timeout");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: pane,
        slot_name: "status".to_string(),
        pattern: "never".to_string(),
        timeout_secs: 0.05,
        response_file: wait_file.clone(),
    });
    // Hidden frames: expiry must also fire on an occluded host, which runs
    // `App::logic` and never `App::ui`.
    h.run_hidden_frames(1);

    let error_file = format!("{wait_file}.err");
    for _ in 0..40 {
        if crate::testing::reply::answered(&error_file) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.run_hidden_frames(1);
    }

    let response = crate::testing::reply::json(&error_file);
    assert_eq!(response["timeout"].as_bool(), Some(true));
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert!(
        !crate::testing::reply::answered(&wait_file),
        "a timed-out wait must leave stdout empty"
    );
}

#[test]
fn slot_wait_invalid_regex_writes_typed_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let wait_file = crate::testing::reply::expect("slot-wait-bad-regex");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: pane,
        slot_name: "status".to_string(),
        pattern: "([unclosed".to_string(),
        timeout_secs: 60.0,
        response_file: wait_file.clone(),
    });
    h.run_frames(1);

    let response = crate::testing::reply::json(&format!("{wait_file}.err"));
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert_eq!(response["timeout"].as_bool(), None);
    assert!(
        response["error"]
            .as_str()
            .expect("error")
            .contains("invalid --until pattern"),
        "unexpected error: {response}"
    );
}

#[test]
fn slot_wait_oversized_timeout_writes_typed_error() {
    // Finite f64 values beyond Duration's range panic in from_secs_f64; the
    // host must reject them as usage errors, never trusting the client.
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let wait_file = crate::testing::reply::expect("slot-wait-huge-timeout");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: pane,
        slot_name: "status".to_string(),
        pattern: "ready".to_string(),
        timeout_secs: 1e308,
        response_file: wait_file.clone(),
    });
    h.run_frames(1);

    let response = crate::testing::reply::json(&format!("{wait_file}.err"));
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert!(
        response["error"]
            .as_str()
            .expect("error")
            .contains("at most"),
        "unexpected error: {response}"
    );
}

#[test]
fn slot_wait_unknown_pane_writes_typed_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);

    let wait_file = crate::testing::reply::expect("slot-wait-no-pane");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: 999_999,
        slot_name: "status".to_string(),
        pattern: "ready".to_string(),
        timeout_secs: 60.0,
        response_file: wait_file.clone(),
    });
    h.run_frames(1);

    let response = crate::testing::reply::json(&format!("{wait_file}.err"));
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert!(
        response["error"]
            .as_str()
            .expect("error")
            .contains("pane 999999 not found"),
        "unexpected error: {response}"
    );
}

#[test]
fn pane_message_fifo_ordering_and_drain_without_clobbering() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();

    for (idx, body) in ["first", "second", "third"].into_iter().enumerate() {
        let send_file = crate::testing::reply::expect(&format!("msg-send-{idx}"));
        h.inject_ipc(HostRequest::PaneMessageSend {
            pane_id: pane,
            payload: body.to_string(),
            submit: false,
            response_file: send_file.clone(),
        });
        h.run_frames(1);
        let ack = crate::testing::reply::json(&send_file);
        assert_eq!(ack["ok"].as_bool(), Some(true));
        assert_eq!(ack["status"].as_str(), Some("queued"));
        assert_eq!(ack["state"].as_str(), Some("queued"));
        assert_eq!(ack["queue_len"].as_u64(), Some((idx + 1) as u64));
        assert_eq!(ack["woke"].as_bool(), Some(false));
    }

    let recv_file = crate::testing::reply::expect("msg-recv-all");
    h.inject_ipc(HostRequest::PaneMessageRecv {
        pane_id: pane,
        wait: false,
        timeout_secs: 0.0,
        response_file: recv_file.clone(),
    });
    h.run_frames(1);

    let drained = crate::testing::reply::json(&recv_file);
    let arr = drained.as_array().expect("JSON array");
    assert_eq!(arr.len(), 3);
    assert_eq!(arr[0]["payload"].as_str(), Some("first"));
    assert_eq!(arr[1]["payload"].as_str(), Some("second"));
    assert_eq!(arr[2]["payload"].as_str(), Some("third"));
    assert!(arr[0]["id"].as_u64().unwrap() < arr[1]["id"].as_u64().unwrap());
    assert!(arr[1]["id"].as_u64().unwrap() < arr[2]["id"].as_u64().unwrap());

    // Subsequent recv without new messages returns an empty array.
    let empty_file = crate::testing::reply::expect("msg-recv-empty");
    h.inject_ipc(HostRequest::PaneMessageRecv {
        pane_id: pane,
        wait: false,
        timeout_secs: 0.0,
        response_file: empty_file.clone(),
    });
    h.run_frames(1);
    let empty = crate::testing::reply::json(&empty_file);
    assert_eq!(empty.as_array().map(Vec::len), Some(0));
}

#[test]
fn pane_message_stamps_sender_pane_id_from_peer_ancestry() {
    let mut h = HostHarness::new();
    let sender_pane = h.add_focused_terminal();
    let receiver_pane = h.app.windows[0]
        .panes
        .keys()
        .copied()
        .find(|&id| id != sender_pane)
        .expect("companion pane in tree");
    let sender_pid = h.terminal_backend(sender_pane).child_pid();

    let send_file = crate::testing::reply::expect("msg-sender-stamp");
    h.inject_socket(
        HostRequest::PaneMessageSend {
            pane_id: receiver_pane,
            payload: "from worker".to_string(),
            submit: false,
            response_file: send_file.clone(),
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            999_999, sender_pid,
        ])),
    );
    h.run_frames(1);

    let ack = crate::testing::reply::json(&send_file);
    assert_eq!(ack["ok"].as_bool(), Some(true));
    assert_eq!(ack["from_pane_id"].as_u64(), Some(sender_pane));
    assert_eq!(ack["sender_pane_id"].as_u64(), Some(sender_pane));

    let recv_file = crate::testing::reply::expect("msg-sender-recv");
    h.inject_ipc(HostRequest::PaneMessageRecv {
        pane_id: receiver_pane,
        wait: false,
        timeout_secs: 0.0,
        response_file: recv_file.clone(),
    });
    h.run_frames(1);

    let drained = crate::testing::reply::json(&recv_file);
    let msg = &drained.as_array().expect("array")[0];
    assert_eq!(msg["from_pane_id"].as_u64(), Some(sender_pane));
    assert_eq!(msg["sender_pane_id"].as_u64(), Some(sender_pane));
    assert_eq!(msg["to_pane_id"].as_u64(), Some(receiver_pane));
    assert_eq!(msg["payload"].as_str(), Some("from worker"));
}

#[test]
fn pane_message_submit_does_not_interrupt_busy_agent() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .expect("pane")
        .set_agent(Some(plexi_protocol::PaneAgentState {
            pane_id: pane,
            state: plexi_protocol::AgentState::Working,
            agent: "codex".into(),
            detail: None,
            session_id: None,
        }));
    h.terminal_backend(pane).enable_input_tap();

    let send_file = crate::testing::reply::expect("msg-busy-submit");
    h.inject_ipc(HostRequest::PaneMessageSend {
        pane_id: pane,
        payload: "hold until idle".to_string(),
        submit: true,
        response_file: send_file.clone(),
    });
    h.run_frames(1);

    let ack = crate::testing::reply::json(&send_file);
    assert_eq!(ack["ok"].as_bool(), Some(true));
    assert_eq!(ack["status"].as_str(), Some("queued"));
    assert_eq!(ack["woke"].as_bool(), Some(false));
    assert!(
        h.app.pending_submits.is_empty(),
        "busy agent must not receive a synthetic submit"
    );
    assert!(
        h.terminal_backend(pane).take_input_tap().is_empty(),
        "busy agent PTY must not be written to"
    );
    assert_eq!(
        h.app.pane_mailboxes.get(&pane).map(|q| q.len()),
        Some(1),
        "message must remain queued in the mailbox"
    );
}

#[test]
fn pane_message_submit_wakes_idle_agent() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .expect("pane")
        .set_agent(Some(plexi_protocol::PaneAgentState {
            pane_id: pane,
            state: plexi_protocol::AgentState::Idle,
            agent: "codex".into(),
            detail: None,
            session_id: None,
        }));
    h.terminal_backend(pane).enable_input_tap();

    let send_file = crate::testing::reply::expect("msg-idle-submit");
    h.inject_ipc(HostRequest::PaneMessageSend {
        pane_id: pane,
        payload: "wake up".to_string(),
        submit: true,
        response_file: send_file.clone(),
    });
    h.run_frames(1);

    let ack = crate::testing::reply::json(&send_file);
    assert_eq!(ack["ok"].as_bool(), Some(true));
    assert_eq!(ack["status"].as_str(), Some("delivered"));
    assert_eq!(ack["woke"].as_bool(), Some(true));
    assert_eq!(
        h.app.pending_submits.len(),
        1,
        "idle agent must have a pending submit registered"
    );
    let tapped = String::from_utf8_lossy(&h.terminal_backend(pane).take_input_tap()).into_owned();
    assert!(
        tapped.contains("plexi pane message recv"),
        "expected wake notice in PTY input tap, got {tapped:?}"
    );
}

#[test]
fn pane_message_recv_wait_completes_when_message_arrives_while_hidden() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();

    let recv_file = crate::testing::reply::expect("msg-recv-wait-hidden");
    h.inject_ipc(HostRequest::PaneMessageRecv {
        pane_id: pane,
        wait: true,
        timeout_secs: 60.0,
        response_file: recv_file.clone(),
    });
    h.run_hidden_frames(1);
    assert!(
        !crate::testing::reply::answered(&recv_file),
        "empty mailbox must park recv --wait"
    );

    let send_file = crate::testing::reply::expect("msg-send-to-waiter");
    h.inject_ipc(HostRequest::PaneMessageSend {
        pane_id: pane,
        payload: "unblock waiter".to_string(),
        submit: false,
        response_file: send_file.clone(),
    });
    h.run_hidden_frames(1);

    let ack = crate::testing::reply::json(&send_file);
    assert_eq!(ack["ok"].as_bool(), Some(true));
    assert_eq!(
        ack["status"].as_str(),
        Some("delivered"),
        "sending to a pane with a parked recv --wait must report delivered"
    );
    assert_eq!(ack["queue_len"].as_u64(), Some(0));

    let received = crate::testing::reply::json(&recv_file);
    let arr = received.as_array().expect("JSON array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["payload"].as_str(), Some("unblock waiter"));
}

#[test]
fn pane_message_recv_wait_times_out_with_typed_timeout_reply() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();

    let recv_file = crate::testing::reply::expect("msg-recv-timeout");
    h.inject_ipc(HostRequest::PaneMessageRecv {
        pane_id: pane,
        wait: true,
        timeout_secs: 0.05,
        response_file: recv_file.clone(),
    });
    h.run_hidden_frames(1);

    let error_file = format!("{recv_file}.err");
    for _ in 0..40 {
        if crate::testing::reply::answered(&error_file) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.run_hidden_frames(1);
    }

    let response = crate::testing::reply::json(&error_file);
    assert_eq!(response["timeout"].as_bool(), Some(true));
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert!(
        !crate::testing::reply::answered(&recv_file),
        "a timed-out recv --wait must leave stdout empty"
    );
}

#[test]
fn pane_slot_read_errors_use_sidecar_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let read_file = crate::testing::reply::expect("slot-missing-read");
    h.inject_ipc(HostRequest::SlotRead {
        pane_id: pane,
        slot_name: "missing".to_string(),
        response_file: read_file.clone(),
    });
    h.run_frames(1);

    assert!(
        !crate::testing::reply::answered(&read_file),
        "read error must not occupy the raw response path"
    );
    let error_file = format!("{read_file}.err");
    let response = crate::testing::reply::json(&error_file);
    assert_eq!(response["ok"].as_bool(), Some(false));
    assert!(response["error"]
        .as_str()
        .expect("error")
        .contains("slot 'missing' not found"));
}

#[test]
fn pane_slot_write_requires_replace_or_append_for_existing_slot() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let first_file = crate::testing::reply::expect("slot-first");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b"first".to_vec(),
        append: false,
        replace: false,
        response_file: first_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&first_file)["ok"].as_bool(),
        Some(true)
    );

    let second_file = crate::testing::reply::expect("slot-second");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b"second".to_vec(),
        append: false,
        replace: false,
        response_file: second_file.clone(),
    });
    h.run_frames(1);
    let second = crate::testing::reply::json(&second_file);
    assert_eq!(second["ok"].as_bool(), Some(false));
    assert!(
        second["error"]
            .as_str()
            .expect("error")
            .contains("already exists"),
        "unexpected error: {second}"
    );

    let read_file = crate::testing::reply::expect("slot-read-after-reject");
    h.inject_ipc(HostRequest::SlotRead {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        response_file: read_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::peek(&read_file).expect("read response"),
        b"first"
    );
}

#[test]
fn pane_slot_write_rejects_content_over_10_mib() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let response_file = crate::testing::reply::expect("slot-too-large");
    let too_large = vec![b'x'; 10 * 1024 * 1024 + 1];
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "big".to_string(),
        content: too_large,
        append: false,
        replace: false,
        response_file: response_file.clone(),
    });
    h.run_frames(1);
    let response = crate::testing::reply::json(&response_file);
    assert_eq!(response["ok"].as_bool(), Some(false));
    let error = response["error"].as_str().expect("error");
    assert!(error.contains("slot 'big'"), "unexpected error: {error}");
    assert!(error.contains("10485761"), "unexpected error: {error}");
}

#[test]
fn pane_slot_append_rejects_final_file_over_10_mib() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let first_file = crate::testing::reply::expect("slot-first");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: vec![b'a'; 10 * 1024 * 1024],
        append: false,
        replace: false,
        response_file: first_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&first_file)["ok"].as_bool(),
        Some(true)
    );

    let append_file = crate::testing::reply::expect("slot-too-large-append");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b"!".to_vec(),
        append: true,
        replace: false,
        response_file: append_file.clone(),
    });
    h.run_frames(1);
    let response = crate::testing::reply::json(&append_file);
    assert_eq!(response["ok"].as_bool(), Some(false));
    let error = response["error"].as_str().expect("error");
    assert!(
        error.contains("slot 'artifact'"),
        "unexpected error: {error}"
    );
    assert!(error.contains("10485761"), "unexpected error: {error}");
}

#[test]
fn pane_slot_append_uses_tracked_path_after_context_root_changes() {
    let first_root = tempfile::tempdir().expect("first root");
    let second_root = tempfile::tempdir().expect("second root");
    let mut h = HostHarness::new();
    h.app
        .set_context_root(first_root.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let write_file = crate::testing::reply::expect("slot-root-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b"hello".to_vec(),
        append: false,
        replace: false,
        response_file: write_file.clone(),
    });
    h.run_frames(1);
    let original_path = crate::testing::reply::json(&write_file)["path"]
        .as_str()
        .expect("slot path")
        .to_string();

    h.app
        .set_context_root(second_root.path().to_path_buf(), None);
    let append_file = crate::testing::reply::expect("slot-root-append");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b" world".to_vec(),
        append: true,
        replace: false,
        response_file: append_file.clone(),
    });
    h.run_frames(1);
    let append = crate::testing::reply::json(&append_file);
    assert_eq!(append["ok"].as_bool(), Some(true));
    assert_eq!(append["path"].as_str(), Some(original_path.as_str()));
    assert_eq!(
        std::fs::read(&original_path).expect("original slot contents"),
        b"hello world"
    );
}

#[test]
fn pane_info_and_list_include_slots_object() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let write_file = crate::testing::reply::expect("slot-info-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b"{} ".to_vec(),
        append: false,
        replace: false,
        response_file: write_file.clone(),
    });
    h.run_frames(1);
    let slot_path = crate::testing::reply::json(&write_file)["path"]
        .as_str()
        .expect("slot path")
        .to_string();

    let info_file = crate::testing::reply::expect("slot-info");
    h.inject_ipc(HostRequest::GetPaneInfo {
        pane_id: pane,
        response_file: info_file.clone(),
    });
    h.run_frames(1);
    let info = crate::testing::reply::json(&info_file);
    assert_eq!(info["slots"]["artifact"].as_str(), Some(slot_path.as_str()));

    let list_file = crate::testing::reply::expect("slot-pane-list");
    h.inject_ipc(HostRequest::ListPanes {
        response_file: list_file.clone(),
        context_id: None,
    });
    h.run_frames(1);
    let list = crate::testing::reply::json(&list_file);
    let pane_entry = list
        .as_array()
        .expect("pane list array")
        .iter()
        .find(|entry| entry["id"].as_u64() == Some(pane))
        .expect("pane entry");
    assert_eq!(
        pane_entry["slots"]["artifact"].as_str(),
        Some(slot_path.as_str())
    );
}

#[test]
fn workspace_clean_slots_lists_and_removes_dead_pane_slot_dirs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let write_file = crate::testing::reply::expect("slot-clean-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b"done".to_vec(),
        append: false,
        replace: false,
        response_file: write_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&write_file)["ok"].as_bool(),
        Some(true)
    );

    let slot_dir = tmp
        .path()
        .join(crate::config::workspace_channel_dir())
        .join("slots")
        .join(pane.to_string());
    assert!(slot_dir.exists(), "slot dir should exist before clean");

    h.app.windows[0].take_pane(pane);

    let dry_run_file = crate::testing::reply::expect("slot-clean-dry-run");
    h.inject_ipc(HostRequest::WorkspaceCleanSlots {
        dry_run: true,
        response_file: dry_run_file.clone(),
    });
    h.run_frames(1);
    let dry_run = crate::testing::reply::json(&dry_run_file);
    assert_eq!(dry_run["ok"].as_bool(), Some(true));
    let dry_run_paths = dry_run["paths"].as_array().expect("paths array");
    assert!(dry_run_paths.iter().any(|path| {
        path.as_str()
            .is_some_and(|path| path == slot_dir.to_string_lossy())
    }));
    assert!(slot_dir.exists(), "dry-run must not remove slot dir");

    let clean_file = crate::testing::reply::expect("slot-clean");
    h.inject_ipc(HostRequest::WorkspaceCleanSlots {
        dry_run: false,
        response_file: clean_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&clean_file)["ok"].as_bool(),
        Some(true)
    );
    assert!(!slot_dir.exists(), "clean should remove dead pane slot dir");
}

#[test]
fn workspace_clean_slots_removes_unregistered_files_for_reused_pane_ids() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_test_pane();

    let slot_dir = tmp
        .path()
        .join(crate::config::workspace_channel_dir())
        .join("slots")
        .join(pane.to_string());
    std::fs::create_dir_all(&slot_dir).expect("create stale slot dir");
    let stale_slot = slot_dir.join("artifact");
    std::fs::write(&stale_slot, b"stale").expect("write stale slot");

    let clean_file = crate::testing::reply::expect("slot-clean-reused-pane");
    h.inject_ipc(HostRequest::WorkspaceCleanSlots {
        dry_run: false,
        response_file: clean_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&clean_file)["ok"].as_bool(),
        Some(true)
    );
    assert!(
        !stale_slot.exists(),
        "unregistered stale slot file should be removed for live pane id"
    );

    let write_file = crate::testing::reply::expect("slot-reused-pane-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane,
        slot_name: "artifact".to_string(),
        content: b"fresh".to_vec(),
        append: false,
        replace: false,
        response_file: write_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&write_file)["ok"].as_bool(),
        Some(true)
    );
}
