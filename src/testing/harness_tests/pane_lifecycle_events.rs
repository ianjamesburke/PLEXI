use super::*;

fn records(pane_id: u64) -> Vec<serde_json::Value> {
    crate::host::plugin_timeline::global()
        .lock()
        .unwrap()
        .events()
        .iter()
        .filter(|event| event.plugin_id == "plexi.host.panes" && event.pane_id == pane_id)
        .map(|event| event.payload.clone().unwrap())
        .collect()
}

#[test]
fn pane_lifecycle_hidden_hook_reports_keep_three_terminal_facts() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    for event in ["Stop", "StopFailure", "SessionEnd"] {
        let request = serde_json::from_value(serde_json::json!({
            "type": "set_agent_state", "pane_id": pane_id,
            "state": "idle", "agent": "claude-code", "session_id": "session-a",
            "event": event
        }))
        .expect("hook provenance must be accepted on the wire");
        h.inject_ipc(request);
        h.hidden_frame();
    }
    let events = records(pane_id);
    let facts: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(
                event["kind"].as_str(),
                Some("turn_finished" | "turn_failed" | "session_ended")
            )
        })
        .collect();
    assert_eq!(
        facts.len(),
        3,
        "each provider terminal fact must appear once: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["kind"] == "agent_idle")
            .count(),
        1,
        "only the normal Stop report announces an idle prompt"
    );
    for (fact, (kind, raw)) in facts.iter().zip([
        ("turn_finished", "Stop"),
        ("turn_failed", "StopFailure"),
        ("session_ended", "SessionEnd"),
    ]) {
        assert_eq!(fact["kind"], kind);
        assert_eq!(fact["provenance"]["raw_event"], raw);
        assert_eq!(fact["provenance"]["session_id"], "session-a");
        assert_eq!(fact["provenance"]["source"], "hook");
        assert!(
            fact.get("exit_status").is_none(),
            "a hook is not an OS exit"
        );
    }
    assert_eq!(
        h.app.windows[0].panes[&pane_id].agent().unwrap().state,
        plexi_protocol::AgentState::Idle
    );
}

#[test]
fn pane_lifecycle_slot_change_contains_final_bytes_and_spawn_is_once() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    for (n, bytes) in [vec![65, 255], vec![66]].into_iter().enumerate() {
        let response = crate::testing::reply::expect(&format!("slot-{n}"));
        h.inject_ipc(plexi_protocol::HostRequest::SlotWrite {
            pane_id,
            slot_name: "status".into(),
            content: bytes,
            append: n != 0,
            replace: false,
            response_file: response.clone(),
        });
        h.hidden_frame();
        assert_eq!(crate::testing::reply::json(&response)["ok"], true);
    }
    h.hidden_frame();
    let events = records(pane_id);
    assert_eq!(events.iter().filter(|e| e["kind"] == "spawned").count(), 1);
    let slots: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "slot_changed")
        .collect();
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0]["value"], serde_json::json!([65, 255]));
    assert_eq!(slots[1]["value"], serde_json::json!([65, 255, 66]));
    assert_eq!(slots[1]["name"], "status");
}
#[test]
fn pane_lifecycle_blocking_reasons_and_legacy_reports_are_not_guessed() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    for reason in [
        Some("permission-prompt"),
        Some("usage-limit"),
        Some("boot-failure"),
        None,
    ] {
        h.inject_ipc(
            serde_json::from_value(serde_json::json!({
                "type": "set_agent_state", "pane_id": pane_id, "state": "blocked",
                "agent": "legacy-agent", "blocked_reason": reason
            }))
            .unwrap(),
        );
        h.hidden_frame();
    }
    let events = records(pane_id);
    let blocked: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "agent_blocked")
        .collect();
    assert_eq!(blocked.len(), 4);
    for (fact, reason) in blocked.iter().zip([
        "permission-prompt",
        "usage-limit",
        "boot-failure",
        "unknown",
    ]) {
        assert_eq!(fact["reason"], reason);
        assert_eq!(fact["provenance"]["source"], "legacy_report");
        assert!(fact["provenance"]["raw_event"].is_null());
    }
}

#[test]
fn pane_lifecycle_exit_unknown_survives_ephemeral_close_without_duplicate() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .unwrap()
        .as_terminal_mut()
        .unwrap()
        .ephemeral = true;
    h.app
        .pty_event_tx
        .send((
            pane_id,
            egui_term::PtyEvent::Exit(egui_term::PtyExitStatus::Unknown),
        ))
        .unwrap();
    h.app
        .pty_event_tx
        .send((
            pane_id,
            egui_term::PtyEvent::Exit(egui_term::PtyExitStatus::Unknown),
        ))
        .unwrap();
    h.hidden_frame();
    assert!(!h
        .app
        .windows
        .iter()
        .any(|win| win.panes.contains_key(&pane_id)));
    let events = records(pane_id);
    let exits: Vec<_> = events.iter().filter(|e| e["kind"] == "exited").collect();
    assert_eq!(
        exits.len(),
        1,
        "exit must be published before removal, once"
    );
    assert_eq!(exits[0]["status"], "unknown");
}

#[test]
fn pane_lifecycle_real_pty_exit_retains_zero_nonzero_and_signal_across_ephemeral_close() {
    let mut h = HostHarness::new();
    let anchor = h.add_test_pane();
    for (cmd, expected_status) in [
        ("exit 0", serde_json::json!({"code": 0})),
        ("exit 23", serde_json::json!({"code": 23})),
        ("kill -9 $$", serde_json::json!({"signal": 9})),
    ] {
        h.focus_pane(anchor);
        h.run_frames(1);
        let pane_id = h
            .app
            .split_focused(true, Some(cmd), true, false, None)
            .expect("split_focused must create an ephemeral terminal pane");

        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while h
            .app
            .windows
            .iter()
            .any(|win| win.panes.contains_key(&pane_id))
        {
            h.hidden_frame();
            assert!(
                std::time::Instant::now() < deadline,
                "ephemeral pane {pane_id} ({cmd}) did not exit and close in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let events = records(pane_id);
        let exits: Vec<_> = events.iter().filter(|e| e["kind"] == "exited").collect();
        assert_eq!(
            exits.len(),
            1,
            "ephemeral pane {pane_id} ({cmd}) must publish exactly one exited event before removal: {events:?}"
        );
        assert_eq!(
            exits[0]["status"], expected_status,
            "ephemeral pane {pane_id} ({cmd}) lost actual PTY exit status"
        );
    }
}

#[test]
fn pane_lifecycle_failed_boot_is_not_reported_ready() {
    for event in ["StopFailure", "SessionEnd"] {
        let mut h = HostHarness::new();
        let pane_id = h.add_test_pane();
        let reply = crate::testing::reply::expect("failed-boot");
        let now = std::time::Instant::now();
        h.app
            .pending_agent_boots
            .push(crate::app::pane_wait::PendingAgentBoot {
                pane_id,
                agent_cmd: "test-agent".into(),
                response_file: reply.clone(),
                requested_at: now,
                expires_at: now + std::time::Duration::from_secs(60),
            });
        h.inject_ipc(
            serde_json::from_value(serde_json::json!({
                "type": "set_agent_state", "pane_id": pane_id, "state": "idle",
                "agent": "test-agent", "event": event
            }))
            .unwrap(),
        );
        h.hidden_frame();
        let response = crate::testing::reply::json(&reply);
        assert_eq!(
            response["ok"], false,
            "terminal provider fact must fail boot: {response}"
        );
        let events = records(pane_id);
        assert!(!events.iter().any(|e| e["kind"] == "agent_booted"));
        assert!(events
            .iter()
            .any(|e| e["kind"] == "agent_blocked" && e["reason"] == "boot-failure"));
    }
}

#[test]
fn agent_spawn_and_done_validates_schema_writes_slots_and_collapses_ephemeral_subcontext() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let master_pane = h.add_focused_terminal();

    let spawn_reply = crate::testing::reply::expect("agent-spawn");
    let schema = serde_json::json!({
        "type": "object",
        "required": ["pr_url"],
        "properties": {
            "pr_url": { "type": "string" }
        }
    });
    h.inject_from_pane(
        master_pane,
        plexi_protocol::HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "worker".into(),
            harness: "codex".into(),
            command: "sleep 30".into(),
            task: Some("Ship stint 0802".into()),
            subcontext: Some("squad-alpha".into()),
            ephemeral: Some(true),
            name: None,
            cwd: None,
            worktree: None,
            result_schema: Some(schema),
            initial_slots: vec![],
            focus: false,
            response_file: spawn_reply.clone(),
        },
    );
    h.hidden_frame();

    let spawned = crate::testing::reply::json(&spawn_reply);
    assert_eq!(spawned["ok"], true, "agent_spawn must succeed: {spawned}");
    let worker_id = spawned["pane_id"].as_u64().expect("worker pane_id");
    let sub_ctx_id = spawned["context_id"].as_u64().expect("subcontext id");
    let portal_id = spawned["portal_pane_id"].as_u64().expect("portal pane_id");

    // Verify worker pane environment and PortalPane rollup (Working).
    let worker_win = h
        .app
        .windows
        .iter()
        .find(|w| w.context_id == sub_ctx_id)
        .expect("subcontext window");
    let term = worker_win.panes[&worker_id]
        .as_terminal()
        .expect("worker terminal");
    assert_eq!(term.parent_pane_id, Some(master_pane));
    assert!(term.ephemeral);
    assert_eq!(
        term.spawn_env.get("PLEXI_PARENT_PANE").map(String::as_str),
        Some(master_pane.to_string().as_str())
    );
    assert_eq!(
        term.spawn_env.get("PLEXI_EPHEMERAL").map(String::as_str),
        Some("1")
    );

    let portal_state = match &h.app.windows[0].panes[&portal_id] {
        crate::host::pane::Pane::Portal(p) => {
            p.context_state.as_ref().expect("portal context_state")
        }
        _ => panic!("expected PortalPane"),
    };
    assert_eq!(portal_state.status, plexi_protocol::ContextStatus::Working);

    // 1. Invalid result payload is rejected synchronously by schema validation.
    let bad_done = crate::testing::reply::expect("agent-done-bad");
    h.inject_ipc(plexi_protocol::HostRequest::AgentDone {
        pane_id: worker_id,
        result: Some(r#"{"wrong": 123}"#.into()),
        summary: Some("incomplete".into()),
        response_file: bad_done.clone(),
    });
    h.hidden_frame();
    let bad_reply = crate::testing::reply::json(&bad_done);
    assert_eq!(bad_reply["ok"], false);
    assert_eq!(bad_reply["error_code"], "invalid_result");

    // 2. Valid result payload commits result, writes `completed` + `summary` slots.
    let good_done = crate::testing::reply::expect("agent-done-good");
    h.inject_ipc(plexi_protocol::HostRequest::AgentDone {
        pane_id: worker_id,
        result: Some(r#"{"pr_url": "https://github.com/org/repo/pull/802"}"#.into()),
        summary: Some("Shipped agent squads".into()),
        response_file: good_done.clone(),
    });
    h.hidden_frame();
    let good_reply = crate::testing::reply::json(&good_done);
    assert_eq!(
        good_reply["ok"], true,
        "valid agent_done must succeed: {good_reply}"
    );

    // 3. Clean exit (code 0) closes the ephemeral worker and auto-collapses the sub-context + PortalPane.
    h.app
        .pty_event_tx
        .send((
            worker_id,
            egui_term::PtyEvent::Exit(egui_term::PtyExitStatus::Code(0)),
        ))
        .unwrap();
    h.hidden_frame();

    assert!(
        !h.app
            .windows
            .iter()
            .any(|w| w.panes.contains_key(&worker_id)),
        "ephemeral worker must close on exit 0"
    );
    assert!(
        !h.app.router.iter().any(|c| c.context_id == sub_ctx_id),
        "subcontext must auto-collapse when last ephemeral worker exits 0"
    );
    assert!(
        !h.app.windows[0].panes.contains_key(&portal_id),
        "PortalPane must be removed when subcontext auto-collapses"
    );

    // 4. Master can still read `completed` and `summary` slots after ephemeral close.
    let summary_slot = crate::testing::reply::expect("slot-summary");
    h.inject_ipc(plexi_protocol::HostRequest::SlotRead {
        pane_id: worker_id,
        slot_name: "summary".into(),
        response_file: summary_slot.clone(),
    });
    h.hidden_frame();
    assert_eq!(
        crate::testing::reply::read_to_string(&summary_slot).unwrap(),
        "Shipped agent squads"
    );
}

#[test]
fn ephemeral_agent_worker_nonzero_crash_retains_pane_and_subcontext_in_error_state() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let master_pane = h.add_focused_terminal();

    let spawn_reply = crate::testing::reply::expect("agent-spawn-crash");
    h.inject_from_pane(
        master_pane,
        plexi_protocol::HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "crasher".into(),
            harness: "claude".into(),
            command: "sleep 30".into(),
            task: Some("Crash task".into()),
            subcontext: Some("squad-crash".into()),
            ephemeral: Some(true),
            name: None,
            cwd: None,
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: spawn_reply.clone(),
        },
    );
    h.hidden_frame();

    let spawned = crate::testing::reply::json(&spawn_reply);
    let worker_id = spawned["pane_id"].as_u64().unwrap();
    let sub_ctx_id = spawned["context_id"].as_u64().unwrap();
    let portal_id = spawned["portal_pane_id"].as_u64().unwrap();

    // Simulate non-zero crash (exit code 1).
    h.app
        .pty_event_tx
        .send((
            worker_id,
            egui_term::PtyEvent::Exit(egui_term::PtyExitStatus::Code(1)),
        ))
        .unwrap();
    h.hidden_frame();

    assert!(
        h.app
            .windows
            .iter()
            .any(|w| w.panes.contains_key(&worker_id)),
        "crashed ephemeral worker must stay open for debugging"
    );
    assert!(
        h.app.router.iter().any(|c| c.context_id == sub_ctx_id),
        "subcontext with crashed worker must not auto-collapse"
    );
    let portal_state = match &h.app.windows[0].panes[&portal_id] {
        crate::host::pane::Pane::Portal(p) => {
            p.context_state.as_ref().expect("portal context_state")
        }
        _ => panic!("expected PortalPane"),
    };
    assert_eq!(
        portal_state.status,
        plexi_protocol::ContextStatus::Error,
        "crashed worker must roll up Error status onto parent PortalPane"
    );
}

#[test]
fn two_tier_escalation_blocked_wakes_parent_without_human_needs_you_and_captures_resume_cmd() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let master_pane = h.add_focused_terminal();
    crate::testing::agent_submission_tests::set_agent(
        &mut h,
        master_pane,
        plexi_protocol::AgentState::Working,
    );
    let mon =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let initial_needs_you_count = mon.host_records().questions(true).len();

    let spawn_reply = crate::testing::reply::expect("agent-spawn-ask");
    h.inject_from_pane(
        master_pane,
        plexi_protocol::HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "implementer".into(),
            harness: "codex".into(),
            command: "sleep 30".into(),
            task: Some("Implement feature".into()),
            subcontext: Some("squad-ask".into()),
            ephemeral: Some(true),
            name: None,
            cwd: None,
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: spawn_reply.clone(),
        },
    );
    h.hidden_frame();
    let spawned = crate::testing::reply::json(&spawn_reply);
    let worker_id = spawned["pane_id"].as_u64().unwrap();
    let portal_id = spawned["portal_pane_id"].as_u64().unwrap();

    // Hook report captures session_id and populates resume_command (`codex resume sess-77`).
    h.inject_ipc(
        serde_json::from_value(serde_json::json!({
            "type": "set_agent_state",
            "pane_id": worker_id,
            "state": "working",
            "agent": "codex",
            "session_id": "sess-77",
            "event": "SessionStart"
        }))
        .unwrap(),
    );
    h.hidden_frame();

    let info_reply = crate::testing::reply::expect("pane-info");
    h.inject_ipc(plexi_protocol::HostRequest::GetPaneInfo {
        pane_id: worker_id,
        response_file: info_reply.clone(),
    });
    h.hidden_frame();
    let info = crate::testing::reply::json(&info_reply);
    assert_eq!(info["resume_command"], "codex resume sess-77");
    assert_eq!(info["parent_pane_id"], master_pane);

    // Tier 1 (`plexi agent ask`): worker transitions to Blocked, writes `question` slot,
    // rolls up `ContextStatus::Blocked` on parent PortalPane, and does NOT file human NeedsYou.
    let ask_reply = crate::testing::reply::expect("agent-ask");
    h.inject_ipc(plexi_protocol::HostRequest::AgentAsk {
        pane_id: worker_id,
        question: "Should we use BTreeMap or HashMap?".into(),
        response_file: ask_reply.clone(),
    });
    h.hidden_frame();

    let ask_json = crate::testing::reply::json(&ask_reply);
    assert_eq!(ask_json["ok"], true);
    assert_eq!(ask_json["state"], "blocked");
    assert_eq!(
        mon.host_records().questions(true).len(),
        initial_needs_you_count,
        "Tier 1 Blocked on a child worker with parent_pane_id must NOT file human NeedsYou"
    );

    let portal_state = match &h.app.windows[0].panes[&portal_id] {
        crate::host::pane::Pane::Portal(p) => {
            p.context_state.as_ref().expect("portal context_state")
        }
        _ => panic!("expected PortalPane"),
    };
    assert_eq!(portal_state.status, plexi_protocol::ContextStatus::Blocked);

    let fleet_reply = crate::testing::reply::expect("fleet");
    h.inject_ipc(plexi_protocol::HostRequest::AgentFleet {
        filter: plexi_protocol::FleetFilter::All,
        response_file: fleet_reply.clone(),
    });
    h.hidden_frame();
    let fleet = crate::testing::reply::json(&fleet_reply);
    let worker = fleet["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|t| t["rows"].as_array().unwrap())
        .find(|r| r["pane_id"] == worker_id)
        .unwrap();
    assert_eq!(worker["blocked_on"]["kind"], "agent");
    assert_eq!(worker["blocked_on"]["pane_id"], master_pane);
    assert_eq!(
        worker["blocked_on"]["question"],
        "Should we use BTreeMap or HashMap?"
    );

    // Tier 2 (`NeedsYou`): escalates to the human and rolls up `ContextStatus::NeedsYou`.
    h.inject_ipc(
        serde_json::from_value(serde_json::json!({
            "type": "set_agent_state",
            "pane_id": worker_id,
            "state": "needs_you",
            "agent": "codex",
            "detail": "Approve production credentials",
            "session_id": "sess-77"
        }))
        .unwrap(),
    );
    h.hidden_frame();

    assert!(
        mon.host_records().questions(true).len() > initial_needs_you_count,
        "Tier 2 NeedsYou must file a human NeedsYou entry"
    );
    let portal_state = match &h.app.windows[0].panes[&portal_id] {
        crate::host::pane::Pane::Portal(p) => {
            p.context_state.as_ref().expect("portal context_state")
        }
        _ => panic!("expected PortalPane"),
    };
    assert_eq!(portal_state.status, plexi_protocol::ContextStatus::NeedsYou);
}

#[test]
fn visual_escalation_portal_summary_and_sidebar_indicators_distinguish_working_blocked_needs_you_and_error(
) {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let master_pane = h.add_focused_terminal();
    crate::testing::agent_submission_tests::set_agent(
        &mut h,
        master_pane,
        plexi_protocol::AgentState::Working,
    );
    let parent_ctx_id = h.app.router.active().context_id;

    let spawn_worker = |h: &mut HostHarness, role: &str| -> (u64, u64) {
        let reply = crate::testing::reply::expect(&format!("spawn-{role}"));
        h.inject_from_pane(
            master_pane,
            plexi_protocol::HostRequest::AgentSpawn {
                anchor_pane: None,
                role: role.into(),
                harness: "codex".into(),
                command: "sleep 30".into(),
                task: Some(format!("Task for {role}")),
                subcontext: Some("squad-visual".into()),
                ephemeral: Some(true),
                name: Some(role.into()),
                cwd: None,
                worktree: None,
                result_schema: None,
                initial_slots: vec![],
                focus: false,
                response_file: reply.clone(),
            },
        );
        h.hidden_frame();
        let spawned = crate::testing::reply::json(&reply);
        (
            spawned["pane_id"].as_u64().unwrap(),
            spawned["portal_pane_id"].as_u64().unwrap(),
        )
    };

    let (w1, portal_id) = spawn_worker(&mut h, "worker-1");
    let (w2, _) = spawn_worker(&mut h, "worker-2");
    let (w3, _) = spawn_worker(&mut h, "worker-3");

    // 1. Two Working + One Blocked -> [2 WORKING · 1 BLOCKED] and amber Blocked indicator.
    for wid in [w1, w2] {
        h.inject_ipc(
            serde_json::from_value(serde_json::json!({
                "type": "set_agent_state",
                "pane_id": wid,
                "state": "working",
                "agent": "codex"
            }))
            .unwrap(),
        );
    }
    h.inject_ipc(
        serde_json::from_value(serde_json::json!({
            "type": "set_agent_state",
            "pane_id": w3,
            "state": "blocked",
            "agent": "codex",
            "detail": "Waiting on schema decision"
        }))
        .unwrap(),
    );
    h.run_frames(2);

    let portal_state = match &h.app.windows[0].panes[&portal_id] {
        crate::host::pane::Pane::Portal(p) => {
            p.context_state.as_ref().expect("portal context_state")
        }
        _ => panic!("expected PortalPane"),
    };
    assert_eq!(portal_state.status, plexi_protocol::ContextStatus::Blocked);
    assert_eq!(
        portal_state.status_summary_badge().as_deref(),
        Some("[2 WORKING \u{b7} 1 BLOCKED]")
    );
    assert_eq!(
        h.app.sidebar_context_indicator_color(parent_ctx_id),
        Some(crate::ui::activity::blocked_color(&h.app.colors)),
        "Parent context sidebar indicator must render amber Blocked color"
    );

    // 2. NeedsYou -> [1 NEEDS YOU] and coral NeedsYou indicator.
    for wid in [w1, w2] {
        h.inject_ipc(
            serde_json::from_value(serde_json::json!({
                "type": "set_agent_state",
                "pane_id": wid,
                "state": "completed",
                "agent": "codex"
            }))
            .unwrap(),
        );
    }
    h.inject_ipc(
        serde_json::from_value(serde_json::json!({
            "type": "set_agent_state",
            "pane_id": w3,
            "state": "needs_you",
            "agent": "codex",
            "detail": "Approve production deploy"
        }))
        .unwrap(),
    );
    h.run_frames(2);

    let portal_state = match &h.app.windows[0].panes[&portal_id] {
        crate::host::pane::Pane::Portal(p) => {
            p.context_state.as_ref().expect("portal context_state")
        }
        _ => panic!("expected PortalPane"),
    };
    assert_eq!(portal_state.status, plexi_protocol::ContextStatus::NeedsYou);
    assert_eq!(
        portal_state.status_summary_badge().as_deref(),
        Some("[1 NEEDS YOU]")
    );
    assert_eq!(
        h.app.sidebar_context_indicator_color(parent_ctx_id),
        Some(crate::ui::activity::needs_you_color(&h.app.colors)),
        "Parent context sidebar indicator must render coral NeedsYou color"
    );
    assert_ne!(
        crate::ui::activity::blocked_color(&h.app.colors),
        crate::ui::activity::needs_you_color(&h.app.colors)
    );

    // 3. Error exit -> [1 ERROR] and danger indicator.
    h.inject_ipc(
        serde_json::from_value(serde_json::json!({
            "type": "set_agent_state",
            "pane_id": w3,
            "state": "completed",
            "agent": "codex"
        }))
        .unwrap(),
    );
    h.hidden_frame();
    for win in &mut h.app.windows {
        if let Some(crate::host::pane::Pane::Terminal(t)) = win.panes.get_mut(&w3) {
            t.exited = true;
            t.exit_status = Some(crate::host::pane_lifecycle::ExitStatus::Code(1));
            t.agent_completed = false;
            t.agent = None;
            t.observed_agent = None;
            t.activity = None;
        }
    }
    h.run_frames(2);

    let portal_state = match &h.app.windows[0].panes[&portal_id] {
        crate::host::pane::Pane::Portal(p) => {
            p.context_state.as_ref().expect("portal context_state")
        }
        _ => panic!("expected PortalPane"),
    };
    assert_eq!(portal_state.status, plexi_protocol::ContextStatus::Error);
    assert_eq!(
        portal_state.status_summary_badge().as_deref(),
        Some("[1 ERROR]")
    );
    assert_eq!(
        h.app.sidebar_context_indicator_color(parent_ctx_id),
        Some(h.app.colors.danger),
        "Parent context sidebar indicator must render danger color on Error"
    );
}
