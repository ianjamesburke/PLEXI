use super::*;

#[test]
fn restored_agent_pane_enforces_permission_posture_on_pane_send() {
    let profile_dir = tempfile::tempdir().expect("profile_dir");
    let _profile_guard = crate::config::set_test_profile_dir(profile_dir.path().to_path_buf());
    let ws_dir = tempfile::tempdir().expect("ws_dir");
    let agent_dir = ws_dir.path().join(".plexi").join("agents").join("lead");
    std::fs::create_dir_all(&agent_dir).expect("create agent dir");
    std::fs::write(agent_dir.join("AGENT.md"), "You are lead.\n").expect("write AGENT.md");
    std::fs::write(
        agent_dir.join("settings.toml"),
        r#"[agent]
id = "lead"
display_name = "Lead"

[harness]
cli = "claude"

[permissions]
default_posture = "allow"
allow = []
ask = ["pane.send"]
"#,
    )
    .expect("write settings.toml");

    let mut tiles = egui_tiles::Tiles::default();
    let t10 = tiles.insert_pane(10);
    let t11 = tiles.insert_pane(11);
    let root_tile = tiles.insert_horizontal_tile(vec![t10, t11]);
    let tree = egui_tiles::Tree::new("restore_gate_tree", root_tile, tiles);

    let ws = crate::workspace::WorkspaceFile {
        assistant_tool_modes: Default::default(),
        version: 3,
        strips: Default::default(),
        conjoined_contexts: Default::default(),
        active_context: 0,
        sidebar_visible: false,
        next_pane_id: 20,
        contexts: vec![crate::host::context::Context {
            name: crate::host::context::ContextName::custom("story"),
            root: ws_dir.path().to_path_buf(),
            description: None,
            context_id: 1,
            parent_id: None,
            depth: 0,
            parked: false,
        }],
        windows: vec![crate::workspace::SavedWindow {
            name: String::new(),
            path: ws_dir.path().to_path_buf(),
            tree,
            panes: vec![
                crate::workspace::SavedPane {
                    authority: None,
                    id: 10,
                    kind: crate::workspace::SavedPaneKind::Terminal,
                    cwd: ws_dir.path().to_path_buf(),
                    name: Some("lead".to_string()),
                    plugin_id: None,
                    plugin_state: None,
                    heartbeat: None,
                    runtime_kind: None,
                    launch: None,
                    slots: std::collections::HashMap::new(),
                    agent_session: Some(crate::workspace::SavedAgentSession {
                        fleet_result: None,
                        fleet_seen: false,
                        fleet_dismissed: false,
                        fleet_done_unseen: false,
                        fleet_since: 0,
                        last_interaction_at: 0,
                        harness: "claude".to_string(),
                        config_name: Some("lead".to_string()),
                        claude_memory: None,
                        definition_source: None,
                        permission_posture: None,
                        session_id: Some("sess-lead-10".to_string()),
                        last_state: plexi_protocol::AgentState::Idle,
                        last_blocked_reason: None,
                        last_detail: None,
                        parent_pane_id: None,
                        spawned_by: Some("human".to_string()),
                        pending_child_results: Vec::new(),
                        ephemeral: false,
                        tail_preview: None,
                        turn_since_completed: false,
                        standby_scrollback_tail: None,
                    }),
                },
                crate::workspace::SavedPane {
                    authority: None,
                    id: 11,
                    kind: crate::workspace::SavedPaneKind::Terminal,
                    cwd: ws_dir.path().to_path_buf(),
                    name: Some("helper".to_string()),
                    plugin_id: None,
                    plugin_state: None,
                    heartbeat: None,
                    runtime_kind: None,
                    launch: None,
                    slots: std::collections::HashMap::new(),
                    agent_session: None,
                },
            ],
            focused_pane: Some(t10),
            grid_x: 0,
            grid_y: 0,
            window_id: 1,
            context_id: 1,
        }],
        context_active_window: std::collections::HashMap::from([(1, 1)]),
    }
    .with_strips_from_windows();
    ws.save_to(profile_dir.path()).expect("save workspace");

    let mut h = HostHarness::from_profile_dir(profile_dir.path());
    let restored_posture = h
        .app
        .pane_ceiling_or_none(10)
        .expect("restored agent pane must have permission posture");
    assert!(
        restored_posture.ask.iter().any(|rule| rule == "pane.send"),
        "expected ask=[\"pane.send\"] after restore, got {restored_posture:?}"
    );
    let saved_after_restore = h.app.windows[0].panes[&10]
        .as_terminal()
        .expect("terminal 10")
        .build_saved_agent_session()
        .expect("saved agent session");
    assert_eq!(
        saved_after_restore.permission_posture.as_ref(),
        Some(&restored_posture),
        "build_saved_agent_session must persist permission_posture"
    );

    let lead_pid = h.app.windows[0].panes[&10]
        .as_terminal()
        .expect("terminal 10")
        .backend
        .child_pid();
    let send_reply = crate::testing::reply::expect("restored-lead-send");
    h.inject_socket(
        HostRequest::SendToPane {
            generated_operation_id: false,
            pane_id: 11,
            text: "hello from restored lead".to_string(),
            submit: false,
            paste: false,
            response_file: Some(send_reply.clone()),
            operation_id: None,
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            lead_pid,
        ])),
    );
    h.hidden_frame();

    let monitor = crate::broker::gate::PermissionMonitor::for_profile(profile_dir.path()).unwrap();
    let pending = monitor.host_records().pending();
    assert_eq!(
        pending.len(),
        1,
        "restored agent pane must enter permission broker and file an ask on pane.send"
    );
    assert_eq!(pending[0].actor_id, "pane:10");
    assert_eq!(pending[0].tool, "pane.send");
}

#[test]
fn pane_send_allow_once_unblocks_parked_call_and_consumes_grant() {
    let mut h = HostHarness::new();
    let target_pane = h.add_focused_terminal();
    let ws = h.workspace_root();
    let agent_dir = ws.join(".plexi").join("agents").join("lead");
    std::fs::create_dir_all(&agent_dir).expect("create agent dir");
    std::fs::write(agent_dir.join("AGENT.md"), "You are lead.\n").expect("write AGENT.md");
    std::fs::write(
        agent_dir.join("settings.toml"),
        r#"[agent]
id = "lead"
display_name = "Lead"

[harness]
cli = "claude"

[permissions]
default_posture = "allow"
allow = []
ask = ["pane.send"]
"#,
    )
    .expect("write settings.toml");

    let (lead_pane, _) = h
        .app
        .spawn_agent_worker_pane(
            "lead",
            "claude",
            "sleep 30",
            "Coordinate",
            None,
            false,
            None,
            Some(ws.clone()),
            None,
            None,
            true,
            None,
        )
        .expect("spawn lead");
    let lead_pid = h.app.windows[0].panes[&lead_pane]
        .as_terminal()
        .expect("lead terminal")
        .backend
        .child_pid();

    let reply_1 = crate::testing::reply::expect("send-parked-1");
    h.inject_socket(
        HostRequest::SendToPane {
            generated_operation_id: false,
            pane_id: target_pane,
            text: "first message".to_string(),
            submit: false,
            paste: false,
            response_file: Some(reply_1.clone()),
            operation_id: None,
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            lead_pid,
        ])),
    );
    h.hidden_frame();

    assert!(
        !crate::testing::reply::answered(&reply_1),
        "SendToPane must stay parked while awaiting approval decision"
    );
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let pending = monitor.host_records().pending();
    assert_eq!(pending.len(), 1);
    let req_id = pending[0].pending_request_id.clone();

    monitor
        .approve_pending(&req_id, crate::broker::gate::ApprovalChoice::Once)
        .expect("approve once");
    h.hidden_frame();

    let json_1 = crate::testing::reply::json(&reply_1);
    assert_eq!(
        json_1["ok"], true,
        "parked SendToPane must proceed once approved: {json_1}"
    );

    // Second send must require a fresh approval because the Once grant was consumed.
    let reply_2 = crate::testing::reply::expect("send-parked-2");
    h.inject_socket(
        HostRequest::SendToPane {
            generated_operation_id: false,
            pane_id: target_pane,
            text: "second message".to_string(),
            submit: false,
            paste: false,
            response_file: Some(reply_2.clone()),
            operation_id: None,
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            lead_pid,
        ])),
    );
    h.hidden_frame();
    assert!(
        !crate::testing::reply::answered(&reply_2),
        "second SendToPane after Once consumption must require a new approval"
    );
    assert_eq!(monitor.host_records().pending().len(), 1);
}

#[test]
fn pane_send_allow_once_retry_consumes_grant_and_succeeds() {
    let mut h = HostHarness::new();
    let target_pane = h.add_focused_terminal();
    h.terminal_backend(target_pane).enable_input_tap();
    let ws = h.workspace_root();
    let agent_dir = ws.join(".plexi").join("agents").join("lead");
    std::fs::create_dir_all(&agent_dir).expect("create agent dir");
    std::fs::write(agent_dir.join("AGENT.md"), "You are lead.\n").expect("write AGENT.md");
    std::fs::write(
        agent_dir.join("settings.toml"),
        r#"[agent]
id = "lead"
display_name = "Lead"

[harness]
cli = "claude"

[permissions]
default_posture = "allow"
allow = []
ask = ["pane.send"]
"#,
    )
    .expect("write settings.toml");

    let (lead_pane, _) = h
        .app
        .spawn_agent_worker_pane(
            "lead",
            "claude",
            "sleep 30",
            "Coordinate",
            None,
            false,
            None,
            Some(ws.clone()),
            None,
            None,
            true,
            None,
        )
        .expect("spawn lead");
    let lead_pid = h.app.windows[0].panes[&lead_pane]
        .as_terminal()
        .expect("lead terminal")
        .backend
        .child_pid();

    let reply_1 = crate::testing::reply::expect("send-retry-1");
    h.inject_socket(
        serde_json::from_value(serde_json::json!({
            "type": "send_to_pane", "pane_id": target_pane, "text": "attempt 1",
            "submit": false, "paste": false, "response_file": reply_1,
            "operation_id": "op-pane-send-1"
        }))
        .unwrap(),
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            lead_pid,
        ])),
    );
    h.hidden_frame();

    // Simulate wait expiry before the user clicks Allow once.
    h.app.pending_send_approvals[0].expires_at =
        std::time::Instant::now() - std::time::Duration::from_secs(1);
    h.hidden_frame();

    let json_1 = crate::testing::reply::json(&reply_1);
    assert!(
        json_1["error"]
            .as_str()
            .is_some_and(|e| e.contains("approval_wait_timeout")),
        "expired wait must report its actual timeout: {json_1}"
    );
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let pending = monitor.host_records().pending();
    assert_eq!(
        pending.len(),
        1,
        "pending request must remain open for late approval"
    );
    let req_id = pending[0].pending_request_id.clone();

    let reconciliation = crate::testing::reply::expect("sender-reconcile");
    let origin = h.app.socket_origin_for_pids(&[lead_pid]);
    h.app.handle_needs_you_api(
        "reconcile",
        &serde_json::json!({"id":"op-pane-send-1"}),
        &origin,
        &reconciliation,
    );
    let reconciled = crate::testing::reply::json(&reconciliation);
    assert_eq!(reconciled["items"][0]["id"], req_id, "{reconciled}");
    assert_eq!(reconciled["continuations"][0]["needs_you_id"], req_id);
    assert_eq!(
        reconciled["continuations"][0]["run_outcome"],
        "retry_required"
    );
    let timed_out = monitor
        .host_records()
        .run(&req_id)
        .expect("reconcilable request");
    assert_eq!(timed_out.operation_id.as_deref(), Some("op-pane-send-1"));
    assert_eq!(
        timed_out.state,
        crate::broker::gate::ContinuationState::Paused
    );
    assert_eq!(timed_out.run_outcome.as_deref(), Some("retry_required"));
    h.app.sync_attention_queue();
    let item = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|item| item.id == req_id)
        .unwrap();
    assert!(
        item.summary.contains("retry"),
        "the approval card must tell the person the caller stopped waiting: {}",
        item.summary
    );

    // User approves Allow once after the initial CLI call timed out.
    monitor
        .approve_pending(&req_id, crate::broker::gate::ApprovalChoice::Once)
        .expect("approve once");
    let late = monitor
        .host_records()
        .run(&req_id)
        .expect("late decision receipt");
    assert_eq!(late.state, crate::broker::gate::ContinuationState::Paused);
    assert_eq!(late.run_outcome.as_deref(), Some("retry_required"));

    // Approval of one payload must not authorize a different payload to the
    // same pane, even when the earlier caller has already timed out.
    let unrelated_reply = crate::testing::reply::expect("send-retry-unrelated");
    h.inject_socket(
        HostRequest::SendToPane {
            generated_operation_id: false,
            pane_id: target_pane,
            text: "unrelated message".to_string(),
            submit: false,
            paste: false,
            response_file: Some(unrelated_reply.clone()),
            operation_id: None,
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            lead_pid,
        ])),
    );
    h.hidden_frame();
    assert!(
        !crate::testing::reply::answered(&unrelated_reply),
        "a different payload must require its own approval"
    );
    assert_eq!(monitor.host_records().pending().len(), 1);

    // Agent retries `pane send` — must consume the Once grant and succeed without asking again.
    let reply_2 = crate::testing::reply::expect("send-retry-2");
    h.inject_socket(
        HostRequest::SendToPane {
            generated_operation_id: false,
            pane_id: target_pane,
            text: "attempt 1".to_string(),
            submit: false,
            paste: false,
            response_file: Some(reply_2.clone()),
            operation_id: Some("op-pane-send-1".into()),
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            lead_pid,
        ])),
    );
    h.hidden_frame();

    let json_2 = crate::testing::reply::json(&reply_2);
    assert_eq!(
        json_2["ok"], true,
        "retry after Allow once must consume the Once grant and succeed: {json_2}"
    );
    assert!(
        monitor.host_records().pending().len() == 1,
        "the unrelated request must remain pending after an exact retry"
    );
    assert_eq!(
        h.app.pending_send_approvals.len(),
        1,
        "an unrelated request must keep its own live waiter"
    );

    // A transport retry of an already executed operation must return a
    // duplicate receipt, not write the same terminal input a second time.
    let duplicate_reply = crate::testing::reply::expect("send-retry-duplicate");
    h.inject_socket(
        HostRequest::SendToPane {
            generated_operation_id: false,
            pane_id: target_pane,
            text: "attempt 1".to_string(),
            submit: false,
            paste: false,
            response_file: Some(duplicate_reply.clone()),
            operation_id: Some("op-pane-send-1".into()),
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            lead_pid,
        ])),
    );
    h.hidden_frame();
    let duplicate = crate::testing::reply::json(&duplicate_reply);
    assert_eq!(duplicate["duplicate"], true, "{duplicate}");
    assert_eq!(
        h.terminal_backend(target_pane).take_input_tap(),
        b"attempt 1",
        "the original send writes once, and the duplicate writes nothing"
    );

    let forged_reply = crate::testing::reply::expect("send-forged-completion");
    h.app.handle_needs_you_api(
        "complete",
        &serde_json::json!({
            "id": "op-pane-send-1", "state": "running"
        }),
        &h.app.socket_origin_for_pids(&[lead_pid]),
        &forged_reply,
    );
    let forged = crate::testing::reply::json(&forged_reply);
    assert_eq!(forged["ok"], false, "{forged}");
    assert_eq!(forged["error_code"], "host_owned_operation", "{forged}");
    assert_eq!(
        monitor.host_records().run("op-pane-send-1").unwrap().state,
        crate::broker::gate::ContinuationState::Completed
    );

    let conflict_reply = crate::testing::reply::expect("send-retry-conflict");
    h.inject_socket(
        HostRequest::SendToPane {
            generated_operation_id: false,
            pane_id: target_pane,
            text: "different text with same id".to_string(),
            submit: false,
            paste: false,
            response_file: Some(conflict_reply.clone()),
            operation_id: Some("op-pane-send-1".into()),
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            lead_pid,
        ])),
    );
    h.hidden_frame();
    let conflict = crate::testing::reply::json(&conflict_reply);
    assert_eq!(
        conflict["error_code"], "operation_id_conflict",
        "{conflict}"
    );
    assert!(
        h.terminal_backend(target_pane).take_input_tap().is_empty(),
        "a conflicting retry must not write terminal input"
    );

    // A third call after the retry consumed the Once grant must ask again.
    let reply_3 = crate::testing::reply::expect("send-retry-3");
    h.inject_socket(
        HostRequest::SendToPane {
            generated_operation_id: false,
            pane_id: target_pane,
            text: "attempt 3".to_string(),
            submit: false,
            paste: false,
            response_file: Some(reply_3.clone()),
            operation_id: None,
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            lead_pid,
        ])),
    );
    h.hidden_frame();
    assert_eq!(
        monitor.host_records().pending().len(),
        2,
        "subsequent call after Once grant was consumed must ask again"
    );

    let parked = h
        .app
        .pending_send_approvals
        .iter_mut()
        .find(|wait| wait.response_file.as_deref() == Some(reply_3.as_str()))
        .expect("third send remains parked");
    // The pane still exists, but the socket client that made this call died.
    // A client that really died: this pid has exited and been reaped.
    let mut exited = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let exited_pid = exited.id();
    exited.wait().unwrap();
    parked.origin = crate::broker::caller::RequestOrigin::Socket(
        crate::broker::caller::SocketCaller::External(crate::broker::caller::PeerWitness {
            pid: exited_pid,
            hops: Vec::new(),
            end: crate::broker::caller::AncestryEnd::ReachedRoot,
        }),
    );
    let disconnected_id = parked.pending_request_id.clone();
    monitor
        .approve_pending(&disconnected_id, crate::broker::gate::ApprovalChoice::Once)
        .expect("approve a disconnected caller");
    h.hidden_frame();
    let disconnected = crate::testing::reply::json(&reply_3);
    assert_eq!(disconnected["error_code"], "caller_disconnected");
    assert!(
        h.terminal_backend(target_pane).take_input_tap().is_empty(),
        "a dead caller's late approval must not write terminal input"
    );
    assert_eq!(
        monitor.host_records().run(&disconnected_id).unwrap().state,
        crate::broker::gate::ContinuationState::Paused
    );

    let denied_id = h
        .app
        .pending_send_approvals
        .iter()
        .find(|wait| wait.response_file.as_deref() == Some(unrelated_reply.as_str()))
        .expect("unrelated waiter remains live")
        .pending_request_id
        .clone();
    monitor
        .approve_pending(&denied_id, crate::broker::gate::ApprovalChoice::Deny)
        .unwrap();
    h.hidden_frame();
    let denied = crate::testing::reply::json(&unrelated_reply);
    assert_eq!(denied["error_code"], "permission_denied");
    assert_eq!(denied["operation_state"], "cancelled");
    assert!(
        h.terminal_backend(target_pane).take_input_tap().is_empty(),
        "a denied request must not write terminal input"
    );
}

#[test]
fn restored_agent_panes_preserve_names_under_osc_title_and_retain_spawner_provenance() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let profile_dir = tempfile::tempdir().expect("profile_dir");
    let _profile_guard = crate::config::set_test_profile_dir(profile_dir.path().to_path_buf());
    let ws_dir = tempfile::tempdir().expect("ws_dir");

    // 1. Spawn `lead` (by human) and `helper` (by `lead`), plus a user-named pane `scratch`,
    //    then save workspace to disk.
    {
        let mut h = HostHarness::from_profile_dir(profile_dir.path());
        h.app.set_context_root(ws_dir.path().to_path_buf(), None);
        let scratch_id = h.add_focused_terminal();
        h.inject_ipc(HostRequest::SetPaneTitle {
            pane_id: scratch_id,
            name: "scratch".to_string(),
        });
        h.hidden_frame();

        let lead_reply = crate::testing::reply::expect("spawn-lead");
        h.inject_in_process(HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "lead".into(),
            harness: "script".into(),
            command: "sleep 30".into(),
            task: None,
            subcontext: None,
            ephemeral: Some(false),
            name: None,
            cwd: Some(ws_dir.path().to_string_lossy().into_owned()),
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: lead_reply.clone(),
        });
        h.hidden_frame();
        let lead_id = crate::testing::reply::json(&lead_reply)["pane_id"]
            .as_u64()
            .expect("lead pane_id");

        let helper_reply = crate::testing::reply::expect("spawn-helper");
        h.inject_from_pane(
            lead_id,
            HostRequest::AgentSpawn {
                anchor_pane: None,
                role: "helper".into(),
                harness: "script".into(),
                command: "sleep 30".into(),
                task: Some("assist lead".into()),
                subcontext: None,
                ephemeral: Some(false),
                name: None,
                cwd: Some(ws_dir.path().to_string_lossy().into_owned()),
                worktree: None,
                result_schema: None,
                initial_slots: vec![],
                focus: false,
                response_file: helper_reply.clone(),
            },
        );
        h.hidden_frame();
        let helper_id = crate::testing::reply::json(&helper_reply)["pane_id"]
            .as_u64()
            .expect("helper pane_id");
        assert_ne!(lead_id, helper_id);

        h.app.save_workspace_now();
    }

    // 2. Restore workspace in a fresh host instance and emit Claude-style OSC titles
    //    on the restored panes.
    let mut h = HostHarness::from_profile_dir(profile_dir.path());
    let pane_ids: Vec<u64> = h.app.windows[0].panes.keys().copied().collect();
    assert!(
        pane_ids.len() >= 3,
        "scratch, lead, and helper must restore"
    );
    for pid in &pane_ids {
        h.app
            .pty_event_tx
            .send((
                *pid,
                egui_term::PtyEvent::Title("✳ Claude Code — /tmp/work".to_string()),
            ))
            .expect("send osc title");
    }
    h.run_frames(1);

    let list_reply = crate::testing::reply::expect("list-after-restore");
    h.inject_ipc(HostRequest::ListPanes {
        context_id: None,
        response_file: list_reply.clone(),
    });
    h.hidden_frame();
    let list_json = crate::testing::reply::json(&list_reply);
    let panes = list_json.as_array().expect("panes array");

    let lead_entry = panes
        .iter()
        .find(|p| p["title"].as_str() == Some("lead"))
        .expect("lead pane must retain stable title 'lead' after restore + OSC title");
    assert_eq!(
        lead_entry["pty_title"].as_str(),
        Some("✳ Claude Code — /tmp/work")
    );
    assert_eq!(lead_entry["spawned_by"].as_str(), Some("human"));

    let helper_entry = panes
        .iter()
        .find(|p| p["title"].as_str() == Some("helper"))
        .expect("helper pane must retain stable title 'helper' after restore + OSC title");
    assert_eq!(
        helper_entry["parent_pane_id"].as_u64(),
        lead_entry["id"].as_u64(),
        "helper must retain parent_pane_id across restore"
    );
    assert_eq!(
        helper_entry["spawned_by"].as_str(),
        Some("agent:lead"),
        "helper must retain spawned_by='agent:lead' across restore"
    );

    let scratch_entry = panes
        .iter()
        .find(|p| p["title"].as_str() == Some("scratch"))
        .expect("user-named pane 'scratch' must retain locked name across restore + OSC title");
    assert_eq!(
        scratch_entry["pty_title"].as_str(),
        Some("✳ Claude Code — /tmp/work")
    );
}

#[test]
fn pane_tree_uses_title_and_script_pane_done_remains_completed() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let human_shell = h.add_focused_terminal();
    let ws_dir = tempfile::tempdir().unwrap();
    h.app.windows[0].path = ws_dir.path().to_path_buf();

    if let Some(pane) = h.app.windows[0].panes.get_mut(&human_shell) {
        if let Some(t) = pane.as_terminal_mut() {
            t.name = Some("proj-demo-1".to_string());
            t.name_locked = true;
            t.spawned_by = Some("human".to_string());
            t.initial_cwd = Some(ws_dir.path().to_path_buf());
        }
    }
    let spawn_reply = crate::testing::reply::expect("spawn-oneshot");
    h.inject_from_pane(
        human_shell,
        HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "oneshot".into(),
            harness: "script".into(),
            command: "sleep 30".into(),
            task: None,
            subcontext: None,
            ephemeral: Some(false),
            name: None,
            cwd: Some(ws_dir.path().to_string_lossy().into_owned()),
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: spawn_reply.clone(),
        },
    );
    h.hidden_frame();
    let oneshot_pane = crate::testing::reply::json(&spawn_reply)["pane_id"]
        .as_u64()
        .expect("oneshot pane_id");

    // 1. Script pane runs `agent done` and then the supervised wrapper reports HarnessExit (`exited_unreported`).
    let done_reply = crate::testing::reply::expect("oneshot-done");
    h.inject_ipc(HostRequest::AgentDone {
        pane_id: oneshot_pane,
        result: Some("{}".to_string()),
        summary: Some("oneshot-ok".to_string()),
        response_file: done_reply.clone(),
    });
    h.hidden_frame();
    let done_json = crate::testing::reply::json(&done_reply);
    assert_eq!(done_json["ok"], true, "done_json: {done_json}");

    h.inject_ipc(HostRequest::SetAgentState {
        pane_id: oneshot_pane,
        state: plexi_protocol::AgentState::ExitedUnreported,
        agent: "script".to_string(),
        detail: Some("harness exited with code 0 without agent done".to_string()),
        session_id: None,
        event: Some("HarnessExit".to_string()),
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();

    // 2. Verify `ListPanes` + `format_pane_tree`: script pane state is Completed (not ExitedUnreported),
    // and `pane tree` labels panes by their actual name/title instead of `"pane"`.
    let list_reply = crate::testing::reply::expect("list-b4");
    h.inject_ipc(HostRequest::ListPanes {
        context_id: None,
        response_file: list_reply.clone(),
    });
    h.hidden_frame();
    let mut panes = crate::testing::reply::json(&list_reply)
        .as_array()
        .expect("panes array")
        .clone();
    let oneshot_entry = panes
        .iter()
        .find(|p| p["id"].as_u64() == Some(oneshot_pane))
        .expect("oneshot entry");
    assert_eq!(
        oneshot_entry["agent"]["state"].as_str(),
        Some("completed"),
        "script pane after agent done + HarnessExit must remain completed, not exited_unreported: {oneshot_entry}"
    );
    assert_eq!(oneshot_entry["agent_completed"].as_bool(), Some(true));

    // Include a synthetic portal entry with only `"title"` (no `"name"`) to verify title fallback.
    panes.push(serde_json::json!({
        "id": 99,
        "type": "portal",
        "title": "portal:2",
        "spawned_by": "human",
        "parent_pane_id": null,
    }));
    let tree_text = crate::cli::pane::format_pane_tree(&panes, false);
    assert!(
        tree_text.contains(&format!("#{human_shell} \"proj-demo-1\"")),
        "pane tree must label terminal pane by name: {tree_text}"
    );
    assert!(
        tree_text.contains(&format!("└── #{oneshot_pane} agent:oneshot \"oneshot\"")),
        "pane tree must label child agent pane by name: {tree_text}"
    );
    assert!(
        tree_text.contains("#99 \"portal:2\""),
        "pane tree must fall back to title when name is absent: {tree_text}"
    );
    assert!(
        !tree_text.contains("\"pane\""),
        "pane tree must not label named/titled panes as \"pane\": {tree_text}"
    );

    // 3. Verify permission banner actor label uses agent name for agent panes and "Terminal pane <id>" for plain terminals.
    assert_eq!(
        h.app
            .approval_actor_label(&crate::broker::principal::RecordOwner::Pane(
                h.app.pane_principal(oneshot_pane).unwrap()
            )),
        format!("Agent oneshot (pane {oneshot_pane})")
    );
    assert_eq!(
        h.app
            .approval_actor_label(&crate::broker::principal::RecordOwner::Pane(
                h.app.pane_principal(human_shell).unwrap()
            )),
        format!("Terminal pane {human_shell}")
    );
}
