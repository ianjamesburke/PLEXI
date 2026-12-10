use super::*;

#[test]
fn reused_pane_number_cannot_read_an_earlier_panes_ask() {
    use serde_json::{json, Value};

    let mut h = HostHarness::new();
    PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let pane = h.add_focused_terminal();
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap()
        .agent_role = Some("worker".into());
    let fleet_state = |h: &HostHarness| {
        h.app
            .agent_inputs()
            .into_iter()
            .find(|input| input.pane_id == pane && input.live)
            .unwrap()
            .state
    };
    let other = h.add_focused_terminal();
    let call = |h: &mut HostHarness, pane, op: &str, payload: &Value| -> Value {
        let origin = h.origin_from_pane(pane);
        assert_eq!(origin.class(), "pane", "{origin:?}");
        let response = crate::testing::reply::expect(op);
        if op == "list" {
            h.app.observe_needs_you(&origin, op, None, None, &response);
        } else {
            h.app.handle_needs_you_api(op, payload, &origin, &response);
        }
        serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
    };

    let ask = call(
        &mut h,
        pane,
        "ask",
        &json!({"summary": "Proceed?", "choices": ["yes", "no"]}),
    );
    assert_eq!(ask["ok"], true, "{ask}");
    let id = ask["id"].as_str().unwrap();
    let by_id = json!({"id": id});
    let listed = call(&mut h, pane, "list", &json!({}));
    assert_eq!(listed["items"][0]["id"], id, "{listed}");
    let shown = call(&mut h, pane, "show", &by_id);
    assert_eq!(shown["item"]["id"], id, "{shown}");
    assert_eq!(shown["continuation"]["needs_you_id"], id, "{shown}");
    assert_eq!(call(&mut h, other, "list", &json!({}))["items"], json!([]));
    assert_eq!(call(&mut h, other, "show", &by_id)["ok"], false);

    assert_eq!(fleet_state(&h), plexi_protocol::AgentState::NeedsYou);
    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap();
    let grant = terminal.authority().unwrap().grant().clone();
    terminal.replace_grant_for_test(grant);
    assert_ne!(fleet_state(&h), plexi_protocol::AgentState::NeedsYou);
    h.app.sync_attention_queue();
    let historical = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == id)
        .unwrap();
    assert_eq!(
        historical.pane_id, 0,
        "desktop history must not navigate to the replacement"
    );

    assert_eq!(call(&mut h, pane, "list", &json!({}))["items"], json!([]));
    assert_eq!(call(&mut h, pane, "show", &by_id)["ok"], false);
    let completion = call(&mut h, pane, "complete", &by_id);
    assert_eq!(completion["ok"], false, "{completion}");
    // Another incarnation's record does not resolve at all.
    assert!(
        completion["error"]
            .as_str()
            .unwrap()
            .contains("unknown continuation"),
        "{completion}"
    );
}

/// A tagged retry and a later `done` report from a pane reusing an earlier
/// pane's number touch only their own incarnation's rows (stint 1743).
#[test]
fn reused_pane_number_neither_reuses_nor_withdraws_an_earlier_panes_ask() {
    use serde_json::{json, Value};

    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let call = |h: &mut HostHarness, op: &str, payload: &Value| -> Value {
        let origin = h.origin_from_pane(pane);
        let response = crate::testing::reply::expect(op);
        h.app.handle_needs_you_api(op, payload, &origin, &response);
        serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
    };
    let retry = json!({"summary": "Proceed?", "run_tag": "op-1"});
    let first = call(&mut h, "ask", &retry);
    let first_id = first["id"].as_str().unwrap().to_string();
    let again = call(&mut h, "ask", &retry);
    assert_eq!(
        again["id"],
        first_id.as_str(),
        "same incarnation retries reuse"
    );

    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap();
    let grant = terminal.authority().unwrap().grant().clone();
    terminal.replace_grant_for_test(grant);

    let later = call(&mut h, "ask", &retry);
    let later_id = later["id"].as_str().unwrap();
    assert_ne!(
        later_id, first_id,
        "a reused number files its own row: {later}"
    );
    assert_eq!(call(&mut h, "show", &json!({"id": later_id}))["ok"], true);

    h.app.sync_attention_queue();
    for id in [first_id.as_str(), later_id] {
        assert!(
            h.app.attention_queue.items.iter().any(|item| item.id == id),
            "desktop missing {id}"
        );
    }

    // The later pane reporting done withdraws only its own question.
    h.app
        .withdraw_agent_attention_items(pane, crate::broker::gate::AgentQuestionEnd::AgentDone);
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let open = |id: &str| {
        monitor
            .host_records()
            .question(id)
            .is_some_and(|i| i.resolution.is_none())
    };
    assert!(open(&first_id), "the earlier pane's question stays open");
    assert!(
        !open(later_id),
        "the later pane's own question is withdrawn"
    );
}

/// Two incarnations reusing one pane number and one operation id each show
/// and complete their own record (stint 1743).
#[test]
fn reused_pane_number_completes_its_own_operation_id() {
    use serde_json::{json, Value};

    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let call = |h: &mut HostHarness, op: &str, payload: &Value| -> Value {
        let origin = h.origin_from_pane(pane);
        let response = crate::testing::reply::expect(op);
        h.app.handle_needs_you_api(op, payload, &origin, &response);
        serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
    };
    let ask = json!({"summary": "Proceed?", "run_tag": "op-1"});
    let op = json!({"id": "op-1", "state": "completed", "receipt": "done"});
    let first = call(&mut h, "ask", &ask)["id"]
        .as_str()
        .unwrap()
        .to_string();
    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap();
    let grant = terminal.authority().unwrap().grant().clone();
    terminal.replace_grant_for_test(grant);
    let second = call(&mut h, "ask", &ask)["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(first, second);

    let shown = call(&mut h, "show", &op);
    assert_eq!(
        shown["continuation"]["needs_you_id"],
        second.as_str(),
        "{shown}"
    );
    let done = call(&mut h, "complete", &op);
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(
        done["continuation"]["needs_you_id"],
        second.as_str(),
        "{done}"
    );

    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let earlier = monitor.host_records().run(&first).unwrap();
    assert_ne!(
        earlier.state,
        crate::broker::gate::ContinuationState::Completed,
        "the earlier incarnation's record is untouched"
    );
}

fn assert_agent_ask_refuses_plain_shell(experiments: &[crate::release::ReleaseFeature]) {
    let _experiments = crate::release::set_test_experiments(experiments);
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let questions = monitor.host_records().questions(true);
    let terminal = h.app.terminal_incarnation(pane_id).unwrap();
    assert!(!terminal.is_agent_pane());
    let slots = terminal.slots.clone();
    let blocked_reason = terminal.last_blocked_reason;
    let waiter = crate::testing::reply::expect("parent-wait");
    h.app.park_agent_tool_wait(pane_id, waiter.as_str());

    let reply = ask_from_pane(&mut h, pane_id, "Which branch?");

    assert_eq!(reply["ok"], false, "{reply}");
    let error = reply["error"].as_str().unwrap();
    assert!(error.contains("requires an agent terminal"), "{error}");
    assert!(error.contains("pane new --agent"), "{error}");
    let terminal = h.app.terminal_incarnation(pane_id).unwrap();
    assert!(!terminal.is_agent_pane());
    assert_eq!(terminal.last_blocked_reason, blocked_reason);
    assert_eq!(terminal.slots, slots);
    assert_eq!(monitor.host_records().questions(true), questions);
    h.app.sync_attention_queue();
    assert!(h.app.attention_queue.items.is_empty());
    assert!(
        !crate::testing::reply::answered(&waiter),
        "refused ask woke the parent waiter"
    );
}

#[test]
fn agent_ask_refuses_plain_shell_without_agent_mesh() {
    assert_agent_ask_refuses_plain_shell(&[]);
}

#[test]
fn agent_ask_refuses_plain_shell_with_agent_mesh() {
    assert_agent_ask_refuses_plain_shell(&[crate::release::ReleaseFeature::AgentMesh]);
}

#[test]
fn agent_ask_refuses_shell_after_own_state_report() {
    use plexi_protocol::AgentState;

    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    h.inject_from_pane(
        pane_id,
        plexi_protocol::HostRequest::SetAgentState {
            pane_id,
            state: AgentState::Working,
            agent: "codex".into(),
            detail: None,
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        },
    );
    h.hidden_frame();
    let terminal = h.app.terminal_incarnation(pane_id).unwrap();
    assert_eq!(terminal.agent.as_ref().unwrap().state, AgentState::Working);
    let slots = terminal.slots.clone();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let questions = monitor.host_records().questions(true);
    let waiter = crate::testing::reply::expect("parent-wait");
    h.app.park_agent_tool_wait(pane_id, waiter.as_str());

    let reply = ask_from_pane(&mut h, pane_id, "Which branch?");

    assert_eq!(reply["ok"], false, "{reply}");
    let error = reply["error"].as_str().unwrap();
    assert!(error.contains("requires an agent terminal"), "{error}");
    let terminal = h.app.terminal_incarnation(pane_id).unwrap();
    assert_eq!(terminal.agent.as_ref().unwrap().state, AgentState::Working);
    assert_eq!(terminal.slots, slots);
    assert_eq!(monitor.host_records().questions(true), questions);
    assert!(
        !crate::testing::reply::answered(&waiter),
        "refused ask woke the parent waiter"
    );
}

#[test]
fn pi_pane_reads_the_choice_picked_in_the_decision_overlay() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    report_state(
        &mut h,
        pane,
        plexi_protocol::AgentState::Idle,
        Some("session_start"),
    );
    let id = file_ask(&mut h, pane, &["tea", "coffee"]);

    h.app.summon_decision_overlay();
    let overlay = h.app.attention_queue.decision_overlay.as_ref().unwrap();
    assert_eq!(overlay.ask_id, id);
    let option = overlay
        .options
        .iter()
        .position(|row| row.label == "coffee")
        .unwrap();
    h.app.arm_decision_overlay_for_test();
    assert!(h.app.pick_decision_overlay_option(option));

    let show = needs_you_call(&mut h, pane, "show", &serde_json::json!({"id": id}));
    assert_eq!(show["ok"], true, "{show}");
    assert_eq!(show["item"]["answer"], "coffee");
    assert_eq!(show["continuation"]["answer"], "coffee");
}

/// The ask is itself a tool call, so every harness reports working after it
/// (stint 1890), including older reports that omitted the event name.
#[test]
fn explicit_ask_stays_open_through_its_agents_state_reports() {
    use plexi_protocol::AgentState;
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
    let typed = file_ask(&mut h, pane, &[]);

    for (state, event) in [
        (AgentState::Working, None),
        (AgentState::Working, Some("PostToolUse")),
        (AgentState::Working, Some("tool_result")),
        (AgentState::Idle, None),
        (AgentState::Idle, Some("Stop")),
        (AgentState::Idle, Some("SessionEnd")),
        (AgentState::Completed, None),
    ] {
        report_state(&mut h, pane, state.clone(), event);
        assert!(is_open(&h, &choice), "choices: {state:?} {event:?}");
        assert!(is_open(&h, &typed), "no choices: {state:?} {event:?}");
    }
    h.app.sync_attention_queue();
    for id in [&choice, &typed] {
        assert!(h.app.attention_queue.items.iter().any(|bar| bar.id == *id));
    }
}

#[test]
fn new_turn_ends_only_an_ask_without_choices() {
    use plexi_protocol::AgentState;
    for event in ["UserPromptSubmit", "before_agent_start"] {
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
        let typed = file_ask(&mut h, pane, &[]);
        report_state(&mut h, pane, AgentState::Working, Some(event));
        assert!(is_open(&h, &choice), "{event}");
        assert!(!is_open(&h, &typed), "{event}");
    }
}

#[test]
fn explicit_ask_ends_on_answer_cancel_reply_and_agent_done() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();

    let answered = file_ask(&mut h, pane, &["tea", "coffee"]);
    monitor
        .answer_needs_you_decided(
            crate::broker::consent::DecisionEvidence::for_test(&answered, "tea"),
            &answered,
            "tea",
        )
        .unwrap();
    assert!(!is_open(&h, &answered));

    let canceled = file_ask(&mut h, pane, &["tea", "coffee"]);
    let kept = file_ask(&mut h, pane, &["tea", "coffee"]);
    let payload = serde_json::json!({"id": canceled, "state": "canceled"});
    let reply = needs_you_call(&mut h, pane, "complete", &payload);
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(!is_open(&h, &canceled));
    assert_eq!(
        monitor.host_records().run(&canceled).unwrap().state,
        crate::broker::gate::ContinuationState::Canceled
    );
    assert!(is_open(&h, &kept), "cancel ends only its own question");

    let other = h.add_test_pane();
    h.app.reply_to_fleet_agent(pane, other, "tea".into());
    assert!(!is_open(&h, &kept));

    let done = file_ask(&mut h, pane, &["tea", "coffee"]);
    h.inject_from_pane(
        pane,
        plexi_protocol::HostRequest::AgentDone {
            pane_id: pane,
            result: None,
            summary: Some("finished".into()),
            response_file: crate::testing::reply::expect("done"),
        },
    );
    h.hidden_frame();
    assert!(!is_open(&h, &done));
}

#[test]
fn agent_ask_survives_tool_reports_and_ends_on_the_next_turn() {
    use plexi_protocol::AgentState;
    let mut h = HostHarness::new();
    let pane = add_unparented_agent(&mut h);
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let reply = ask_from_pane(&mut h, pane, "Which branch?");
    assert_eq!(reply["ok"], true, "{reply}");
    let id = monitor
        .host_records()
        .open()
        .into_iter()
        .find(|row| row.summary == "Which branch?")
        .unwrap()
        .id;
    report_state(&mut h, pane, AgentState::Working, Some("PostToolUse"));
    assert!(is_open(&h, &id));
    report_state(&mut h, pane, AgentState::Working, Some("UserPromptSubmit"));
    assert!(!is_open(&h, &id));
}

#[test]
fn agent_ask_does_not_reuse_a_state_reports_row() {
    use plexi_protocol::AgentState;
    let mut h = HostHarness::new();
    let pane = add_unparented_agent(&mut h);
    h.inject_from_pane(
        pane,
        plexi_protocol::HostRequest::SetAgentState {
            pane_id: pane,
            state: AgentState::NeedsYou,
            agent: "codex".into(),
            detail: Some("Which branch?".into()),
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        },
    );
    h.hidden_frame();
    ask_from_pane(&mut h, pane, "Which branch?");
    report_state(&mut h, pane, AgentState::Working, Some("PostToolUse"));
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let open = monitor.host_records().open();
    assert_eq!(open.len(), 1, "{open:?}");
    assert!(open[0].details.as_ref().unwrap().explicit_ask);
}

/// The marker is written only for an explicit ask, so a record without it
/// keeps its earlier meaning.
#[test]
fn blocked_run_clears_when_the_run_resumes_and_carries_no_ask_marker() {
    use plexi_protocol::AgentState;
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    report_state(&mut h, pane, AgentState::Blocked, None);
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let row = monitor
        .host_records()
        .open()
        .into_iter()
        .find(|row| row.kind == NeedsYouKind::BlockedRun)
        .unwrap();
    let details = serde_json::to_value(row.details.unwrap()).unwrap();
    assert!(details.get("explicit_ask").is_none(), "{details}");
    report_state(&mut h, pane, AgentState::Working, None);
    assert!(!is_open(&h, &row.id));
}

#[test]
fn agent_ask_from_unparented_agent_files_human_question_without_agent_mesh() {
    let _experiments = crate::release::set_test_experiments(&[]);
    let mut h = HostHarness::new();
    let pane_id = add_unparented_agent(&mut h);
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let question = "Which branch?";

    let reply = ask_from_pane(&mut h, pane_id, question);

    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["state"], "blocked");
    assert!(reply["parent_pane_id"].is_null());
    let terminal = h.app.terminal_incarnation(pane_id).unwrap();
    assert_eq!(
        terminal.agent.as_ref().unwrap().state,
        plexi_protocol::AgentState::Blocked
    );
    let slot = std::fs::read(&terminal.slots["question"]).unwrap();
    let slot: serde_json::Value = serde_json::from_slice(&slot).unwrap();
    assert_eq!(slot["question"], question);
    let questions = monitor.host_records().questions(true);
    assert_eq!(questions.len(), 1, "{questions:?}");
    assert_eq!(questions[0].kind, NeedsYouKind::Question);
    assert_eq!(questions[0].summary, question);
    assert_eq!(questions[0].actor.pane().unwrap().number(), pane_id);
    h.app.sync_attention_queue();
    assert!(h
        .app
        .attention_queue
        .items
        .iter()
        .any(|item| item.id == questions[0].id));
}

/// The queue is rebuilt several times a frame, so a question that outlives
/// its pane must not trace the missing requester on every rebuild (stint 1892).
#[test]
fn open_question_traces_its_missing_requester_once_per_change() {
    let mut h = HostHarness::new();
    let pane = add_unparented_agent(&mut h);
    let kept = h.add_focused_terminal();
    ask_from_pane(&mut h, pane, "Which branch?");
    let traces = |logs: &crate::testing::test_log::LogCapture, pane: u64| {
        let line = format!("pane_authority: pane {pane} has no current requester");
        logs.lines().iter().filter(|l| **l == line).count()
    };

    let logs = crate::testing::test_log::capture();
    h.app.close_pane_by_id(pane);
    for _ in 0..5 {
        h.frame(egui::RawInput::default());
    }
    assert!(
        h.app
            .attention_queue
            .items
            .iter()
            .any(|bar| bar.summary == "Which branch?"),
        "the question outlives its pane"
    );
    assert_eq!(traces(&logs, pane), 1);

    // Each time a pane loses its requester is its own fact.
    for lost in 1..=2 {
        let terminal = h.app.windows[0]
            .panes
            .get_mut(&kept)
            .unwrap()
            .terminal_incarnation_mut()
            .unwrap();
        let live = terminal.authority().unwrap().clone();
        assert!(h.app.pane_principal(kept).is_some());
        live.revoke();
        for _ in 0..5 {
            assert!(h.app.pane_principal(kept).is_none());
        }
        assert_eq!(traces(&logs, kept), lost);
        h.app.windows[0]
            .panes
            .get_mut(&kept)
            .unwrap()
            .terminal_incarnation_mut()
            .unwrap()
            .replace_grant_for_test(live.grant().clone());
    }
}

#[test]
fn agent_ask_reports_a_question_that_was_not_filed() {
    let mut h = HostHarness::new();
    let pane_id = add_unparented_agent(&mut h);
    // An empty question is refused by the Needs You store.
    let body = ask_from_pane(&mut h, pane_id, "");
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("not filed"),
        "{body}"
    );
}

/// Stint 2038: typed scopes reach the overlay model as data. A card with
/// one Run of four commands, one Connect and one Timer shows exactly those
/// scopes, each argv argument its own element, nothing truncated.
#[test]
fn typed_scopes_reach_the_overlay_model_with_each_argument_separate() {
    let mut h = crate::testing::HostHarness::new();
    h.add_focused_terminal();
    let ws = tempfile::tempdir().unwrap();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let fixture = crate::broker::ask::run_fixture();
    let admitted = monitor.admit_cli_operation(
        crate::broker::gate::AdmitRequest {
            call_id: "call-2038",
            tool: "cli.op.mutate",
            input_json: r#"{"cli_operation_id":"task.set","binding":"task.set#b","values":{}}"#,
            principal: &crate::broker::principal::Principal::plugin("board", None),
            actor_scope: crate::broker::ActorScope::User,
            trust_origin: "host",
            workspace_root: ws.path(),
            context_id: 0,
            package_id: "pkg",
            instance_id: 0,
            target_type: crate::broker::TargetType::CliOperation,
        },
        &fixture,
    );
    let crate::broker::gate::Admission::Required { pending_request_id } = admitted else {
        panic!("expected an ask");
    };
    h.app.sync_attention_queue();
    assert!(h.app.open_decision_overlay_for_ask(&pending_request_id));
    let overlay = h.app.attention_queue.decision_overlay.as_ref().unwrap();
    let ask = overlay
        .ask
        .as_ref()
        .expect("the overlay receives typed scopes");
    assert_eq!(ask.scopes, fixture.scopes);
    let crate::broker::ask::Scope::Run { commands, .. } = &ask.scopes[0] else {
        panic!("{:?}", ask.scopes);
    };
    assert_eq!(commands.len(), 4);
    assert_eq!(commands[0].argv, ["set", "--priority=p1", "--", "task one"]);
    for command in commands {
        for arg in &command.argv {
            assert!(
                overlay.command_text.contains(arg.as_str()),
                "{arg} cut from the overlay"
            );
        }
    }
    assert_eq!(ask.lifetimes[0], crate::broker::ask::Lifetime::Once);
}
