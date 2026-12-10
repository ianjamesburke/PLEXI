use super::decision_tests::BrokerDecision;
use super::*;

/// Release run 45334300550: an unparented agent asks a question from its
/// own pane (`plexi agent report --state blocked --event AskQuestion`,
/// run as the pane's command over the real socket). The host files it,
/// and the asking pane reads it back from `needs-you list`; a process
/// outside every pane sees only what it filed (stint 1285).
#[cfg(target_os = "macos")]
#[test]
fn pane_reads_back_the_question_its_agent_report_filed() {
    const QUESTION: &str = "Signing continuity acceptance question";
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("ask.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).expect("bind");
    crate::app::serve_test_socket(listener, h.ipc_tx.clone());
    // The frame `agent_report_cli` sends, with the pane id the host gave
    // this pane's environment.
    let script = dir.path().join("ask.sh");
    let frame = format!(
        r#"{{"type":"set_agent_state","pane_id":%s,"state":"blocked","agent":"signing-continuity","detail":"{QUESTION}","event":"AskQuestion"}}"#
    );
    std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '{frame}\\n' \"$PLEXI_PANE_ID\" | /usr/bin/nc -U '{}'\nexec /bin/sleep 60\n",
                sock.display()
            ),
        )
        .expect("write script");
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("chmod");
    let context = h.app.router.active().context_id;
    let before = h.app.windows.len();
    let launch = h
        .app
        .test_terminal_launch(context, None, Some(&script.to_string_lossy()));
    h.app.create_page_at(91, 91, context, launch);
    assert_eq!(h.app.windows.len(), before + 1, "the pane's PTY spawned");
    let pane = *h.app.windows.last().unwrap().panes.keys().next().unwrap();

    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !monitor
        .host_records()
        .questions(true)
        .iter()
        .any(|item| item.summary == QUESTION)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the pane's own report filed no question"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let list = |h: &mut HostHarness, origin: crate::broker::caller::RequestOrigin, name: &str| {
        let path = crate::testing::reply::expect(name);
        h.app.observe_needs_you(&origin, "list", None, None, &path);
        let body = crate::testing::reply::json(&path);
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["summary"] == QUESTION)
            .count()
    };
    let own = h.origin_from_pane(pane);
    assert_eq!(
        list(&mut h, own, "pane.json"),
        1,
        "the asking pane sees its question"
    );
    let outside = h.app.socket_origin_for_pids(&[std::process::id()]);
    assert_eq!(
        list(&mut h, outside, "outside.json"),
        0,
        "an outside process sees only what it filed"
    );

    // A later incarnation under the same pane number, as after a
    // restart, reads nothing: not by list, not by id.
    let id = monitor
        .host_records()
        .questions(true)
        .into_iter()
        .find(|item| item.summary == QUESTION)
        .unwrap()
        .id;
    let show = |h: &mut HostHarness, origin: crate::broker::caller::RequestOrigin, name: &str| {
        let path = crate::testing::reply::expect(name);
        let payload = serde_json::json!({ "id": id });
        h.app.handle_needs_you_api("show", &payload, &origin, &path);
        let body = crate::testing::reply::json(&path);
        body["ok"] == true
    };
    let own = h.origin_from_pane(pane);
    assert!(
        show(&mut h, own, "show-own.json"),
        "the asking pane shows its question"
    );
    let terminal = h
        .app
        .windows
        .iter_mut()
        .find_map(|window| window.panes.get_mut(&pane))
        .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
        .unwrap();
    let grant = terminal.authority().unwrap().grant().clone();
    terminal.replace_grant_for_test(grant);
    let later = h.origin_from_pane(pane);
    assert_eq!(
        list(&mut h, later.clone(), "later.json"),
        0,
        "a reused number lists nothing"
    );
    assert!(
        !show(&mut h, later, "show-later.json"),
        "a reused number shows nothing"
    );
}

fn claude_question_fixture() -> (serde_json::Value, serde_json::Value) {
    use serde_json::json;
    let permission: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/claude-question-permission-request.json"
    ))
    .unwrap();
    let mut pre = permission.clone();
    pre["hook_event_name"] = json!("PreToolUse");
    pre["tool_use_id"] = json!("toolu_015sfZe7qQJm5a7UZnFvtnHY");
    (pre, permission)
}

fn send_claude_question_event(
    h: &mut HostHarness,
    origin: &crate::broker::caller::RequestOrigin,
    payload: &serde_json::Value,
) -> String {
    let response = crate::testing::reply::expect("claude-hook");
    h.app
        .handle_needs_you_api("claude_hook", payload, origin, &response);
    response
}

fn read_claude_question_reply(response: &str) -> serde_json::Value {
    crate::testing::reply::json(response)
}

#[test]
fn decision_overlay_answers_a_background_pane_without_moving_focus() {
    assert_background_pane_answer_keeps_key_until_release("enter", b"\r", false);
}

#[test]
fn decision_overlay_digit_answer_keeps_key_and_text_until_release() {
    assert_background_pane_answer_keeps_key_until_release("2", b"2", false);
}

#[test]
fn decision_overlay_held_key_is_released_when_the_window_loses_focus() {
    assert_background_pane_answer_keeps_key_until_release("2", b"2", true);
}

#[test]
fn queue_ask_enter_answers_in_place() {
    assert_background_pane_answer("enter", b"\r", false, |h| {
        h.frame(crate::app::key_str_to_egui_raw_input("cmd+i").unwrap());
        assert!(h.app.attention_queue.open);
        h.frame(crate::app::key_str_to_egui_raw_input("enter").unwrap());
    });
}

#[test]
fn queue_ask_click_answers_in_place() {
    assert_background_pane_answer("2", b"2", false, |h| {
        h.frame(crate::app::key_str_to_egui_raw_input("cmd+i").unwrap());
        assert!(h.app.attention_queue.open);
        h.run_frames(2);
        let bar_id = h.app.attention_queue.selected_bar_id.as_ref().unwrap();
        let row = h
            .app
            .ctx
            .read_response(egui::Id::new(("queue_bar_activate", bar_id)))
            .expect("rendered attention queue row");
        h.frame(egui::RawInput {
            events: BrokerDecision::click_events(row.rect.center()),
            ..Default::default()
        });
    });
}

fn assert_background_pane_answer_keeps_key_until_release(
    key: &str,
    terminal_bytes: &[u8],
    lose_focus_before_release: bool,
) {
    assert_background_pane_answer(key, terminal_bytes, lose_focus_before_release, |h| {
        h.frame(crate::app::key_str_to_egui_raw_input("cmd+alt+b").unwrap());
    });
}

fn assert_background_pane_answer(
    key: &str,
    terminal_bytes: &[u8],
    lose_focus_before_release: bool,
    open: impl FnOnce(&mut HostHarness),
) {
    let mut h = HostHarness::new();
    let focused = h.add_focused_terminal();
    let asking = h.add_focused_terminal();
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[asking], asking, Some("Research".into())));
    let origin = h.origin_from_pane(asking);
    let (pre, permission) = claude_question_fixture();
    assert_eq!(
        read_claude_question_reply(&send_claude_question_event(&mut h, &origin, &pre))["ok"],
        true
    );
    let response = send_claude_question_event(&mut h, &origin, &permission);
    assert!(!crate::testing::reply::answered(&response));

    assert!(h.app.jump_to_pane_at_columns(focused));
    let win = h.app.active_window;
    let context = h.app.router.active().context_id;
    let tile = h.app.windows[win].focused_pane.unwrap();
    assert_ne!(h.app.find_pane_in_any_window(asking).unwrap().0, win);
    h.app.windows[win].zoom_to(tile);
    let assert_location = |h: &HostHarness| {
        assert_eq!(h.app.active_focused_pane_id(), Some(focused));
        assert_eq!(h.app.active_window, win);
        assert_eq!(h.app.router.active().context_id, context);
        assert_eq!(h.app.windows[win].zoomed_pane, Some(tile));
    };
    assert_location(&h);
    h.terminal_backend(focused).enable_input_tap();
    h.app
        .terminal_incarnation(asking)
        .unwrap()
        .backend
        .enable_input_tap();
    open(&mut h);
    assert_location(&h);
    h.run_frames(2);
    let overlay = h.app.attention_queue.decision_overlay.as_ref().unwrap();
    assert_eq!(overlay.pane_id, asking);
    assert_eq!(overlay.selected_idx, 0);

    h.frame(crate::app::key_str_to_egui_raw_input("y").unwrap());
    h.press_key(egui::Key::ArrowDown, egui::Modifiers::NONE);
    assert_location(&h);
    assert_eq!(
        h.app
            .attention_queue
            .decision_overlay
            .as_ref()
            .unwrap()
            .selected_idx,
        1,
        "ArrowDown must reach the decision overlay"
    );
    assert!(!crate::testing::reply::answered(&response));

    let key_tap = || crate::app::key_str_to_egui_raw_input(key).unwrap();
    let pick_input = || {
        let mut input = key_tap();
        input.events.pop(); // Hold the key across frames.
        input
    };
    h.frame(pick_input());
    assert_location(&h);
    assert!(h.app.attention_queue.decision_overlay.is_none());
    assert!(
        h.terminal_backend(focused).take_input_tap().is_empty(),
        "typing, navigation and submission must stay out of the focused terminal"
    );
    assert!(
        h.app
            .terminal_incarnation(asking)
            .unwrap()
            .backend
            .take_input_tap()
            .is_empty(),
        "only the hook reply should deliver the answer to the asking pane"
    );
    h.run_frames(2);
    let reply = read_claude_question_reply(&response);
    assert_eq!(
        reply["decision"]["hookSpecificOutput"]["decision"]["updatedInput"]["answers"]
            ["Which color do you pick?"],
        "Blue",
        "{reply}"
    );
    assert!(crate::testing::reply::take(&response).is_some());

    let mut repeat_input = pick_input();
    if let egui::Event::Key { repeat, .. } = &mut repeat_input.events[0] {
        *repeat = true;
    }
    h.frame(repeat_input);
    assert_location(&h);
    assert_eq!(
        h.terminal_backend(focused).take_input_tap(),
        b"",
        "held {key} must stay out of the focused terminal"
    );

    if lose_focus_before_release {
        // The key-up never arrives: another app owned it.
        // Covered by another app: eframe runs `logic` but never `ui`.
        h.hidden_frame_with(vec![egui::Event::WindowFocused(false)]);
        h.frame(egui::RawInput {
            events: vec![egui::Event::WindowFocused(true)],
            ..Default::default()
        });
    } else {
        let mut release_input = key_tap();
        release_input.events.drain(..release_input.events.len() - 1);
        h.frame(release_input);
    }
    assert_location(&h);
    assert!(h.terminal_backend(focused).take_input_tap().is_empty());

    h.frame(key_tap());
    assert_location(&h);
    assert_eq!(h.terminal_backend(focused).take_input_tap(), terminal_bytes);
    assert!(crate::testing::reply::take(&response).is_none());
}

#[test]
fn claude_question_hook_files_one_answerable_card() {
    use serde_json::json;
    let mut h = HostHarness::new();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let pane = h.add_focused_terminal();
    let origin = h.origin_from_pane(pane);
    let (pre, permission) = claude_question_fixture();
    let registration = send_claude_question_event(&mut h, &origin, &pre);
    let registration = read_claude_question_reply(&registration);
    assert_eq!(registration["ok"], true, "{registration}");
    let response = send_claude_question_event(&mut h, &origin, &permission);
    assert!(
        !crate::testing::reply::answered(&response),
        "PermissionRequest waits for the person"
    );
    let rows = monitor.host_records().questions(true);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].summary,
        permission["tool_input"]["questions"][0]["question"]
    );
    assert_eq!(rows[0].actor.pane().unwrap().number(), pane);
    let id = &rows[0].id;
    let grant_count = monitor.grant_store().records().len();
    let duplicate = send_claude_question_event(&mut h, &origin, &permission);
    assert!(read_claude_question_reply(&duplicate)["decision"].is_null());
    assert_eq!(monitor.host_records().questions(true).len(), 1);
    h.app
        .withdraw_agent_attention_items(pane, crate::broker::gate::AgentQuestionEnd::AgentDone);
    assert_eq!(monitor.host_records().questions(true).len(), 1);

    h.app.sync_attention_queue();
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == *id)
        .unwrap();
    assert_eq!(
        bar.options
            .iter()
            .map(|opt| opt.label.as_str())
            .collect::<Vec<_>>(),
        ["Red", "Blue"]
    );
    assert_eq!(
        h.app.resolve_attention_destination(bar),
        AttentionDestination::DecisionOverlay(id.clone())
    );
    assert!(h.app.open_decision_overlay_for_ask(id));
    h.app.arm_decision_overlay_for_test();
    assert!(h.app.pick_decision_overlay_option(1));
    assert!(!h.app.pick_decision_overlay_option(0));
    let ctx = h.app.ctx.clone();
    h.app.service_claude_questions(&monitor, &ctx);

    let mut expected = permission["tool_input"].clone();
    expected["answers"] = json!({"Which color do you pick?": "Blue"});
    let reply = read_claude_question_reply(&response);
    assert_eq!(
        reply["decision"]["hookSpecificOutput"]["decision"],
        json!({
            "behavior": "allow", "updatedInput": expected,
        })
    );
    assert_eq!(
        monitor.host_records().run(id).unwrap().state,
        crate::broker::gate::ContinuationState::Running
    );
    let mut post = pre;
    post["hook_event_name"] = json!("PostToolUse");
    post["tool_input"] = expected.clone();
    post["tool_response"] = expected;
    let settled = send_claude_question_event(&mut h, &origin, &post);
    assert!(read_claude_question_reply(&settled)["decision"].is_null());
    let run = monitor.host_records().run(id).unwrap();
    assert_eq!(run.state, crate::broker::gate::ContinuationState::Completed);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&run.receipt.unwrap()).unwrap()["answers"]
            ["Which color do you pick?"],
        "Blue"
    );
    assert_eq!(monitor.grant_store().records().len(), grant_count);
}

#[test]
fn claude_question_tui_wins_before_hook_reply() {
    use serde_json::json;
    for submit_desktop_in_same_frame in [false, true] {
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let pane = h.add_focused_terminal();
        let origin = h.origin_from_pane(pane);
        let (mut pre, permission) = claude_question_fixture();
        send_claude_question_event(&mut h, &origin, &pre);
        let reply = send_claude_question_event(&mut h, &origin, &permission);
        let id = monitor.host_records().questions(true)[0].id.clone();
        assert!(h.app.open_decision_overlay_for_ask(&id));
        if submit_desktop_in_same_frame {
            h.app.arm_decision_overlay_for_test();
            assert!(h.app.pick_decision_overlay_option(1));
        }
        pre["hook_event_name"] = json!("PostToolUse");
        pre["tool_input"]["answers"] = json!({"Which color do you pick?": "Red"});
        pre["tool_response"] = pre["tool_input"].clone();
        send_claude_question_event(&mut h, &origin, &pre);

        assert!(read_claude_question_reply(&reply)["decision"].is_null());
        h.app.sync_attention_queue();
        assert!(h.app.attention_queue.decision_overlay.is_none());
        assert!(monitor.host_records().questions(true).is_empty());
        let run = monitor.host_records().run(&id).unwrap();
        assert_eq!(run.state, crate::broker::gate::ContinuationState::Completed);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&run.receipt.unwrap()).unwrap()["answers"]
                ["Which color do you pick?"],
            "Red"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&run.answer.unwrap()).unwrap()
                ["Which color do you pick?"],
            "Red"
        );
        // A retry of the same permission request has no registered tool and
        // cannot obtain the old answer.
        let replay = send_claude_question_event(&mut h, &origin, &permission);
        assert!(read_claude_question_reply(&replay)["decision"].is_null());
    }
}

#[test]
fn claude_question_group_submits_choices_in_order_and_other_text() {
    use serde_json::json;
    let mut h = HostHarness::new();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let pane = h.add_focused_terminal();
    let origin = h.origin_from_pane(pane);
    let (mut pre, mut permission) = claude_question_fixture();
    let mut second = pre["tool_input"]["questions"][0].clone();
    second["question"] = json!("Which colors should we include? ");
    second["multiSelect"] = json!(true);
    pre["tool_input"]["questions"]
        .as_array_mut()
        .unwrap()
        .push(second);
    permission["tool_input"] = pre["tool_input"].clone();
    let capture = crate::testing::test_log::capture();
    send_claude_question_event(&mut h, &origin, &pre);
    let response = send_claude_question_event(&mut h, &origin, &permission);
    let id = monitor.host_records().questions(true)[0].id.clone();
    assert!(h.app.open_decision_overlay_for_ask(&id));
    h.app.arm_decision_overlay_for_test();
    assert!(
        !h.app.pick_decision_overlay_option(1),
        "first choice is a draft"
    );
    assert!(!h.app.pick_decision_overlay_option(1));
    assert!(!h.app.pick_decision_overlay_option(0));
    assert!(!h.app.pick_decision_overlay_option(2));
    let group = h
        .app
        .attention_queue
        .decision_overlay
        .as_mut()
        .unwrap()
        .grouped
        .as_mut()
        .unwrap();
    assert_eq!(group.current, 1);
    group.drafts[1].other = Some("custom color canary".into());
    assert!(!crate::testing::reply::answered(&response));
    assert!(h.app.pick_decision_overlay_option(3));
    let ctx = h.app.ctx.clone();
    h.app.service_claude_questions(&monitor, &ctx);
    let expected_answers = json!({
        "Which color do you pick?": "Blue",
        "Which colors should we include? ": "Red, Blue, custom color canary",
    });
    assert_eq!(
        read_claude_question_reply(&response)["decision"]["hookSpecificOutput"]["decision"]
            ["updatedInput"]["answers"],
        expected_answers
    );

    let mut post = pre;
    post["hook_event_name"] = json!("PostToolUse");
    post["tool_response"] = json!({"answers": expected_answers});
    let settled = send_claude_question_event(&mut h, &origin, &post);
    assert!(read_claude_question_reply(&settled)["decision"].is_null());
    let run = monitor.host_records().run(&id).unwrap();
    assert_eq!(run.state, crate::broker::gate::ContinuationState::Completed);

    let bridge_traces = [
        "claude_question:",
        "consent_guard: witnessed",
        "needs_you: desktop answered",
        "permission_seal: desktop decision overlay answered",
        "continuation: completed",
    ];
    let records = capture.records();
    let traces: Vec<_> = records
        .iter()
        .filter(|(level, line)| {
            *level == log::Level::Info
                && bridge_traces.iter().any(|prefix| line.starts_with(prefix))
        })
        .map(|(_, line)| line.as_str())
        .collect();
    assert_eq!(
        traces,
        [
            format!("claude_question: id={id} waiting for pane={pane}"),
            format!("consent_guard: witnessed id={id}"),
            format!("needs_you: desktop answered {id} run_outcome=unblocked"),
            format!(
                "permission_seal: desktop decision overlay answered id={id} resolution=approved"
            ),
            format!("claude_question: id={id} answer sent=true awaiting PostToolUse"),
            format!(
                "continuation: completed run_id={} state=completed",
                run.run_id
            ),
            format!("claude_question: id={id} settled reason=PostToolUse"),
        ],
        "bridge INFO traces must contain only identifiers and outcomes"
    );
    for content in [
        "Which color do you pick?",
        "Which colors should we include?",
        "Blue",
        "Red",
        "custom color canary",
    ] {
        assert!(
            records.iter().all(|(_, line)| !line.contains(content)),
            "desktop answer leaked into logs"
        );
    }

    let desktop_choice = "desktop overlay choice canary";
    let desktop_id = monitor
        .file_needs_you_with_details(
            NeedsYouFile {
                kind: NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::Pane(
                    h.app.pane_principal(pane).unwrap(),
                ),
                resource: format!("pane:{pane}"),
                summary: "Choose a branch".into(),
                expires_at: None,
                run_tag: None,
            },
            Some(crate::broker::gate::NeedsYouDetails {
                choices: vec![desktop_choice.into(), "another branch".into()],
                pane_id: Some(pane),
                ..Default::default()
            }),
        )
        .unwrap();
    assert!(h.app.open_decision_overlay_for_ask(&desktop_id));
    h.app.arm_decision_overlay_for_test();
    let before_answer = capture.records().len();
    h.app.request_decision_overlay_option(0);
    assert_eq!(
        monitor
            .host_records()
            .question(&desktop_id)
            .unwrap()
            .answer
            .as_deref(),
        Some(desktop_choice)
    );
    let records = capture.records();
    let decision_logs = &records[before_answer..];
    let outcome = format!("needs_you: resolved {desktop_id} answered");
    assert!(decision_logs
        .iter()
        .any(|(level, line)| *level == log::Level::Info && line == &outcome));
    for (_, line) in decision_logs {
        assert!(
            !line.contains("option=")
                && !line.contains("option_idx=")
                && !line.contains("choice_1")
                && !line.contains(desktop_choice),
            "desktop overlay answer leaked into logs: {line}"
        );
    }
}

#[test]
fn claude_question_stale_keys_pane_reuse_and_timeout_fall_back() {
    use serde_json::json;
    let mut h = HostHarness::new();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let pane = h.add_focused_terminal();
    let origin = h.origin_from_pane(pane);
    let (mut pre, permission) = claude_question_fixture();
    let fallback = send_claude_question_event(&mut h, &origin, &permission);
    assert!(read_claude_question_reply(&fallback)["decision"].is_null());
    let ctx = h.app.ctx.clone();

    send_claude_question_event(&mut h, &origin, &pre);
    let response = send_claude_question_event(&mut h, &origin, &permission);
    let expiry = monitor.host_records().questions(true)[0]
        .expires_at
        .unwrap();
    let mut wrong = pre.clone();
    wrong["hook_event_name"] = json!("PostToolUseFailure");
    wrong["tool_use_id"] = json!("toolu_other");
    send_claude_question_event(&mut h, &origin, &wrong);
    assert!(
        !crate::testing::reply::answered(&response),
        "a stale completion cannot withdraw the card"
    );
    monitor.set_now_for_test(expiry);
    h.app.service_claude_questions(&monitor, &ctx);
    assert!(monitor.host_records().questions(true).is_empty());
    assert!(read_claude_question_reply(&response)["decision"].is_null());

    pre["tool_use_id"] = json!("toolu_next");
    send_claude_question_event(&mut h, &origin, &pre);
    let response = send_claude_question_event(&mut h, &origin, &permission);
    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap();
    let grant = terminal.authority().unwrap().grant().clone();
    terminal.replace_grant_for_test(grant);
    h.app.service_claude_questions(&monitor, &ctx);
    assert!(monitor.host_records().questions(true).is_empty());
    assert!(read_claude_question_reply(&response)["decision"].is_null());
    let later = h.origin_from_pane(pane);
    let response = send_claude_question_event(&mut h, &later, &permission);
    assert!(read_claude_question_reply(&response)["decision"].is_null());
}

#[test]
fn claude_question_restart_retires_open_and_never_replays_submitted() {
    use crate::broker::gate::{ContinuationState, NeedsYouResolution};
    let mut h = HostHarness::new();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let pane = h.add_focused_terminal();
    let origin = h.origin_from_pane(pane);
    let (mut pre, mut permission) = claude_question_fixture();
    send_claude_question_event(&mut h, &origin, &pre);
    let reply = send_claude_question_event(&mut h, &origin, &permission);
    let answered = monitor.host_records().questions(true)[0].id.clone();
    assert!(h.app.open_decision_overlay_for_ask(&answered));
    h.app.arm_decision_overlay_for_test();
    assert!(h.app.pick_decision_overlay_option(1));
    let ctx = h.app.ctx.clone();
    h.app.service_claude_questions(&monitor, &ctx);
    assert!(!read_claude_question_reply(&reply)["decision"].is_null());

    pre["tool_use_id"] = serde_json::json!("toolu_pending");
    pre["tool_input"]["questions"][0]["question"] = serde_json::json!("Another question?");
    permission["tool_input"] = pre["tool_input"].clone();
    send_claude_question_event(&mut h, &origin, &pre);
    send_claude_question_event(&mut h, &origin, &permission);
    let waiting = monitor.host_records().questions(true)[0].id.clone();

    let restored = PermissionMonitor::open_profile(h.profile_dir()).unwrap();
    assert!(restored
        .host_records()
        .questions(true)
        .iter()
        .all(|row| !row.is_claude_question()));
    assert_eq!(
        restored
            .host_records()
            .question(&waiting)
            .unwrap()
            .resolution,
        Some(NeedsYouResolution::Retired)
    );
    assert_eq!(
        restored.host_records().run(&waiting).unwrap().state,
        ContinuationState::Canceled
    );
    assert_eq!(
        restored.host_records().run(&answered).unwrap().state,
        ContinuationState::OutcomeUnknown
    );
}

#[test]
fn claude_question_suppresses_only_the_native_fallback_while_live() {
    use plexi_protocol::{AgentState, HostRequest};
    let mut h = HostHarness::new();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let pane = h.add_focused_terminal();
    let origin = h.origin_from_pane(pane);
    let (pre, permission) = claude_question_fixture();
    h.app.handle_pane_ipc_request(
        origin.clone(),
        HostRequest::SetAgentState {
            pane_id: pane,
            state: AgentState::Blocked,
            agent: "claude-code".into(),
            detail: Some("AskUserQuestion".into()),
            session_id: pre["session_id"].as_str().map(str::to_owned),
            event: Some("PermissionRequest".into()),
            blocked_reason: None,
            hook: None,
        },
    );
    h.app.sync_attention_queue();
    assert!(h.app.attention_queue.items.iter().any(|bar| {
        bar.category == QueueCategory::Ask
            && h.app.resolve_attention_destination(bar) == AttentionDestination::SourcePane(pane)
    }));
    send_claude_question_event(&mut h, &origin, &pre);
    send_claude_question_event(&mut h, &origin, &permission);
    h.app.sync_attention_queue();
    let asks: Vec<_> = h
        .app
        .attention_queue
        .items
        .iter()
        .filter(|bar| bar.category == QueueCategory::Ask)
        .collect();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert!(matches!(
        h.app.resolve_attention_destination(asks[0]),
        AttentionDestination::DecisionOverlay(_)
    ));
    assert_eq!(
        monitor
            .host_records()
            .questions(true)
            .iter()
            .filter(|row| row.is_claude_question())
            .count(),
        1
    );
}

#[test]
fn claude_question_ambiguous_registration_leaves_claude_in_charge() {
    let mut h = HostHarness::new();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let pane = h.add_focused_terminal();
    let origin = h.origin_from_pane(pane);
    let (mut pre, permission) = claude_question_fixture();
    send_claude_question_event(&mut h, &origin, &pre);
    pre["tool_use_id"] = serde_json::json!("toolu_another");
    send_claude_question_event(&mut h, &origin, &pre);
    let response = send_claude_question_event(&mut h, &origin, &permission);
    assert!(read_claude_question_reply(&response)["decision"].is_null());
    assert!(monitor.host_records().questions(true).is_empty());
}
