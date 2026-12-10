use super::*;

// -- DrawCommand routing --------------------------------------------------

/// Regression guard for PR #536: `AiQuery` was silently dropped into
/// `pending_frame` (visual buffer) instead of being routed through
/// `route_command`. Confirmed by the fact that routing state stays
/// unchanged — the command was never dispatched.
///
/// Uses a pane with no `ai.query` capability (withheld / first-run).
/// With the consent-auto-trigger fix, the withheld path defers the query
/// and queues a consent prompt instead of emitting an immediate AiResponse.
/// Either path proves the routing regression was not reintroduced: if
/// AiQuery were dropped into `pending_frame`, neither the deferred queue
/// nor the pending prompt would be populated.

#[test]
fn add_test_pane_appears_in_snapshot() {
    let mut h = HostHarness::new();
    assert!(h.state().open_panes.is_empty());

    let pane = h.add_test_pane();
    let snap = h.state();
    assert!(snap.open_panes.contains(&pane));
    assert_eq!(
        snap.pane_titles.get(&pane).map(|s| s.as_str()),
        Some("Test App")
    );
}

/// Regression guard for the per-frame `ViewportCommand::Title` repaint loop:
/// `egui::Context::send_viewport_cmd` unconditionally requests an immediate
/// repaint, so any host code that sends a viewport command every frame pins
/// the render loop at the display refresh rate (uncapped when occluded).
/// An idle, settled frame must not request an immediate repaint.

#[test]
fn two_test_panes_have_distinct_ids() {
    let mut h = HostHarness::new();
    let p1 = h.add_test_pane();
    let p2 = h.add_test_pane();
    assert_ne!(p1, p2);
    let snap = h.state();
    assert_eq!(snap.open_panes.len(), 2);
}

#[test]
fn pane_status_request_routes_through_host_and_returns_composite_evidence() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .expect("terminal pane")
        .set_agent(Some(plexi_protocol::PaneAgentState {
            pane_id,
            state: plexi_protocol::AgentState::Working,
            agent: "codex".to_string(),
            detail: Some("Bash(cargo test)".to_string()),
            session_id: None,
        }));

    let response_file = crate::testing::reply::expect("pane-status");
    h.inject_ipc(HostRequest::PaneStatus {
        pane_id,
        response_file: response_file.clone(),
    });
    h.run_frames(1);

    let response = crate::testing::reply::json(&response_file);
    assert_eq!(response["verdict"], "working");
    assert_eq!(response["confidence"], "high");
    assert_eq!(response["agent_state"], "working");
    assert_eq!(response["detail"], "Bash(cargo test)");
    assert!(response.get("status_bar").is_some());
    assert!(response.get("status_bar_truncated").is_some());
    assert!(response.get("last_buffer_line").is_some());
}

#[test]
fn pane_status_request_fails_loudly_for_unknown_pane() {
    let mut h = HostHarness::new();
    let response_file = crate::testing::reply::expect("pane-status-missing");
    h.inject_ipc(HostRequest::PaneStatus {
        pane_id: u64::MAX,
        response_file: response_file.clone(),
    });
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&response_file)["error"],
        format!("pane {} not found", u64::MAX)
    );
}

#[test]
fn pane_heartbeat_off_removes_configured_state() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let response = crate::testing::reply::expect("heartbeat-off");
    h.inject_ipc(HostRequest::PaneHeartbeat {
        pane_id: pane,
        every_ms: Some(60_000),
        text: Some("cycle".into()),
        while_idle_only: None,
        off: false,
        response_file: Some(response.clone()),
    });
    h.run_frames(1);
    assert!(h.app.pane_heartbeats.contains_key(&pane));
    h.inject_ipc(HostRequest::PaneHeartbeat {
        pane_id: pane,
        every_ms: None,
        text: None,
        while_idle_only: None,
        off: true,
        response_file: Some(response),
    });
    h.run_frames(1);
    assert!(!h.app.pane_heartbeats.contains_key(&pane));
}

#[test]
fn pane_heartbeat_skips_when_working() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    h.app.pane_heartbeats.insert(
        pane,
        crate::app::PaneHeartbeat {
            every: std::time::Duration::from_secs(60),
            text: "cycle".into(),
            while_idle_only: true,
            next_fire: std::time::Instant::now(),
        },
    );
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
    h.run_frames(1);
    assert!(h.app.pending_submits.is_empty());
}

#[test]
fn pane_heartbeat_fires_when_idle() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    h.app.pane_heartbeats.insert(
        pane,
        crate::app::PaneHeartbeat {
            every: std::time::Duration::from_secs(60),
            text: "cycle".into(),
            while_idle_only: true,
            next_fire: std::time::Instant::now(),
        },
    );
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
    h.run_frames(1);
    assert_eq!(h.app.pending_submits.len(), 1);
}

#[test]
fn pane_heartbeat_persists_with_pane_state() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let response = crate::testing::reply::expect("heartbeat-persistence");
    h.inject_ipc(HostRequest::PaneHeartbeat {
        pane_id: pane,
        every_ms: Some(300_000),
        text: Some("cycle".into()),
        while_idle_only: None,
        off: false,
        response_file: Some(response),
    });
    h.run_frames(1);

    // Workspace saves are debounced off the UI thread (stint 0548); the
    // heartbeat handler only marks the workspace dirty. Force the flush here
    // so the test observes deterministic persistence instead of racing the
    // 1s debounce tick.
    h.app.save_workspace_now();

    let saved = crate::workspace::WorkspaceFile::load().expect("saved workspace");
    let heartbeat = saved
        .windows
        .iter()
        .flat_map(|window| &window.panes)
        .find(|saved_pane| saved_pane.id == pane)
        .and_then(|saved_pane| saved_pane.heartbeat.as_ref())
        .expect("heartbeat persisted with pane");
    assert_eq!(heartbeat.every_ms, 300_000);
    assert_eq!(heartbeat.text, "cycle");
    assert!(heartbeat.while_idle_only);
}

#[test]
fn pane_state_ipc_returns_non_empty_semantic_tree_for_live_builtin_view() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    h.run_frames(2);

    let response_file = crate::testing::reply::expect("pane-state-builtin");
    h.inject_ipc(HostRequest::GetPaneState {
        pane_id,
        response_file: response_file.clone(),
        stale_after_secs: None,
        capture_lines: None,
    });
    h.run_hidden_frames(1);

    let response = crate::testing::reply::json(&response_file);
    assert_eq!(response["type"], "view");
    assert!(
        response["semantic"]["roots"]
            .as_array()
            .is_some_and(|roots| !roots.is_empty()),
        "pane state must expose at least one semantic root; response={response}"
    );
    assert!(
        response["semantic"]["nodes"]
            .as_array()
            .is_some_and(|nodes| !nodes.is_empty()),
        "pane state must expose at least one semantic node; response={response}"
    );
}

#[test]
fn pane_state_reports_failed_for_python_guest_that_dies_at_import() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let plugin_dir = tmp.path().join("import-failure");
    std::fs::create_dir(&plugin_dir).expect("create fixture plugin directory");
    std::fs::write(
        plugin_dir.join("manifest.toml"),
        r#"schema_version = 2

[runtime]
python_compat = true
kind = "python"
entry = "main.py"


[plugin]
id = "import-failure"
name = "Import Failure"
version = "0.1.0"
description = "HostHarness import-failure fixture"

[plugin.capabilities]
capabilities = []

[[contributes.views]]
id = "import-failure.main"
default = true
"#,
    )
    .expect("write fixture manifest");
    std::fs::write(
        plugin_dir.join("main.py"),
        "raise ImportError('fixture import failure')\n",
    )
    .expect("write fixture entry");

    let mut h = HostHarness::new();
    h.app
        .trust_plugin_path_for_test(&plugin_dir.to_string_lossy());
    h.app
        .launch_view_by_path_with_layout(&plugin_dir.to_string_lossy(), None, None, &[])
        .expect("launch fixture plugin");
    let pane_id = *h
        .state()
        .open_panes
        .last()
        .expect("fixture view pane appears");
    let pane = h.app.windows[h.app.active_window]
        .panes
        .get_mut(&pane_id)
        .and_then(Pane::as_view_mut)
        .expect("fixture view pane");
    let ViewRuntime::Python(runtime) = &mut pane.runtime else {
        panic!("fixture must launch through the Python runtime");
    };
    runtime.record_runtime_stderr_for_test(
        "Traceback (most recent call last):\n  File \"main.py\", line 1, in <module>\nImportError: fixture import failure\n",
    );
    assert_eq!(runtime.lifecycle().0, "failed");

    let response_file = crate::testing::reply::expect("pane-state-import-failure");
    h.inject_ipc(HostRequest::GetPaneState {
        pane_id,
        response_file: response_file.clone(),
        stale_after_secs: None,
        capture_lines: None,
    });
    h.run_hidden_frames(1);

    let response = crate::testing::reply::json(&response_file);
    assert_eq!(response["lifecycle"], "failed", "response={response}");
    assert!(
        response["failure"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("ImportError: fixture import failure")),
        "response={response}"
    );
    // The exact envelope check `plexi pane state` runs must read this failed
    // guest's response as a SUCCESS — guest failure is payload, not transport.
    assert!(
        matches!(
            crate::cli::reply::HostReply::decode(Ok(response.to_string())),
            crate::cli::reply::HostReply::Payload(_)
        ),
        "failed-guest pane state must not trip the CLI error envelope: response={response}"
    );
    assert!(
        response.get("error").is_none(),
        "success responses must not carry a top-level `error` key: response={response}"
    );
}

/// `plexi pane state` always carries `claimed_state`, `observed_state`, and
/// `stale_claim` together, even for a builtin view pane that never wrote a
/// `status` slot: `claimed_state` and `stale_claim` are `null`, but the keys
/// — and a populated `observed_state` — are always present. Proves the JSON
/// shape (stint 0665).
#[test]
fn pane_state_response_always_carries_claimed_and_observed_state_together() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    h.run_frames(2);

    let response_file = crate::testing::reply::expect("pane-state-liveness-shape");
    h.inject_ipc(HostRequest::GetPaneState {
        pane_id,
        response_file: response_file.clone(),
        stale_after_secs: None,
        capture_lines: None,
    });
    h.run_hidden_frames(1);

    let response = crate::testing::reply::json(&response_file);
    assert!(
        response.get("claimed_state").is_some(),
        "response must carry claimed_state even when null: response={response}"
    );
    assert!(
        response.get("observed_state").is_some(),
        "response must carry observed_state: response={response}"
    );
    assert!(
        response.get("stale_claim").is_some(),
        "response must carry stale_claim even when null: response={response}"
    );
    assert!(response["claimed_state"].is_null(), "response={response}");
    assert!(response["stale_claim"].is_null(), "response={response}");
    assert!(
        response["observed_state"]["process_alive"].is_boolean(),
        "response={response}"
    );
}

/// A worker that ends its turn while its `status` slot still reads
/// `impl:working` (stint 1130): the process is alive and the claim is fresh, so
/// neither `process_alive` nor `stale_claim` says anything is wrong. The host's
/// agent detector does know the turn ended, and `pane state` must put that
/// next to the claim as a typed condition instead of leaving a supervisor to
/// take the slot's word for it.
#[test]
fn pane_state_reports_an_ended_agent_turn_next_to_a_working_claim() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();

    let slot_response = crate::testing::reply::expect("pane-liveness-working-claim");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id,
        slot_name: "status".to_string(),
        content: b"impl:working".to_vec(),
        append: false,
        replace: false,
        response_file: slot_response.clone(),
    });
    h.run_frames(1);
    assert_eq!(crate::testing::reply::json(&slot_response)["ok"], true);

    let set_agent_state = |h: &mut HostHarness, state: plexi_protocol::AgentState| {
        h.app.windows[0]
            .panes
            .get_mut(&pane_id)
            .expect("terminal pane")
            .set_agent(Some(plexi_protocol::PaneAgentState {
                pane_id,
                state,
                agent: "codex".to_string(),
                detail: None,
                session_id: None,
            }));
    };
    let pane_state = |h: &mut HostHarness, name: &str| {
        let response_file = crate::testing::reply::expect(name);
        h.inject_ipc(HostRequest::GetPaneState {
            pane_id,
            response_file: response_file.clone(),
            stale_after_secs: None,
            capture_lines: None,
        });
        h.run_hidden_frames(1);
        crate::testing::reply::json(&response_file)
    };

    // Control: while the agent is in a turn the claim is corroborated.
    set_agent_state(&mut h, plexi_protocol::AgentState::Working);
    let working = pane_state(&mut h, "pane-liveness-agent-working");
    assert_eq!(
        working["agent_activity"]["state"], "working",
        "response={working}"
    );
    assert_eq!(
        working["agent_activity"]["in_turn"], true,
        "response={working}"
    );
    assert!(
        working["inactive_claim"].is_null(),
        "a claim made by an agent that is in a turn is not inactive: response={working}"
    );

    // The failure: the turn ended and the slot was never updated.
    set_agent_state(&mut h, plexi_protocol::AgentState::Idle);
    let ended = pane_state(&mut h, "pane-liveness-agent-turn-ended");
    assert_eq!(
        ended["claimed_state"]["value"], "impl:working",
        "the agent's claim must still be reported verbatim: response={ended}"
    );
    assert_eq!(ended["agent_activity"]["state"], "idle", "response={ended}");
    assert_eq!(
        ended["agent_activity"]["in_turn"], false,
        "response={ended}"
    );
    assert_eq!(
        ended["inactive_claim"]["reason"], "agent_turn_ended",
        "a claim outliving the agent's turn must be raised as a typed condition: response={ended}"
    );
    assert_eq!(
        ended["inactive_claim"]["agent_state"], "idle",
        "response={ended}"
    );
}

/// The wedge this stint closes: an agent's own `status` slot still reads
/// `running` while the host observes the pane's process is dead. Both facts
/// must be reported truthfully and separately — the claim is not
/// overwritten and the observation is not suppressed by it.
#[test]
#[ignore = "requires-pty"]
fn pane_state_reports_dead_process_truthfully_even_while_claimed_state_says_running() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();

    let slot_response = crate::testing::reply::expect("pane-liveness-slot-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id,
        slot_name: "status".to_string(),
        content: b"running:step-3".to_vec(),
        append: false,
        replace: false,
        response_file: slot_response.clone(),
    });
    h.run_frames(1);
    assert_eq!(crate::testing::reply::json(&slot_response)["ok"], true);

    // Simulate the wedge: the process dies without the host ever seeing the
    // exit event (`t.exited` stays false), exactly like the live incident —
    // the pane's own claim goes stale, kernel liveness does not.
    let shell_pid = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(|pane| pane.as_terminal())
        .expect("terminal pane")
        .backend
        .child_pid();
    // Held, the shell's owner neither reports the exit nor reaps the shell,
    // so it stays a zombie while the host answers (stint 1826).
    let owner_held = egui_term::pane_close_testing::HOLD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    unsafe {
        libc::kill(shell_pid as libc::pid_t, libc::SIGKILL);
    }
    crate::host::pane_liveness::wait_until_exited_unreaped(shell_pid);

    let response_file = crate::testing::reply::expect("pane-liveness-dead-process");
    h.inject_ipc(HostRequest::GetPaneState {
        pane_id,
        response_file: response_file.clone(),
        stale_after_secs: None,
        capture_lines: None,
    });
    h.run_hidden_frames(1);
    drop(owner_held);

    let response = crate::testing::reply::json(&response_file);
    assert_eq!(
        response["claimed_state"]["value"], "running:step-3",
        "the agent's claim must be reported verbatim: response={response}"
    );
    assert_eq!(
        response["observed_state"]["process_alive"], false,
        "the host must observe the killed process as dead regardless of the claim: response={response}"
    );
}

/// A fresh claim with no output past the caller-supplied window raises a
/// typed `stale-claim` condition; the same claim with no window given raises
/// nothing, because no default may be invented (stint 0665's Ruling).
#[test]
#[ignore = "requires-pty"]
fn pane_state_raises_stale_claim_only_when_a_window_is_given_and_exceeded() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();

    let slot_response = crate::testing::reply::expect("pane-liveness-stale-slot-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id,
        slot_name: "status".to_string(),
        content: b"running".to_vec(),
        append: false,
        replace: false,
        response_file: slot_response.clone(),
    });
    h.run_frames(1);
    assert_eq!(crate::testing::reply::json(&slot_response)["ok"], true);

    // Keep the live PTY's receiver alive but stop draining it during these
    // queries, so late shell output cannot overwrite the controlled timestamp.
    let (_isolated_tx, isolated_rx) = std::sync::mpsc::channel();
    let _live_pty_rx = std::mem::replace(&mut h.app.pty_event_rx, isolated_rx);

    // Back-date the last observed PTY output well past any reasonable
    // window, without touching the claim.
    h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .and_then(|pane| pane.as_terminal_mut())
        .expect("terminal pane")
        .last_pty_output_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(600));

    // Model output arriving after the back-date, regardless of shell timing.
    h.app
        .pty_event_tx
        .send((pane_id, egui_term::PtyEvent::Wakeup))
        .expect("queue PTY wakeup");

    let no_window_response = crate::testing::reply::expect("pane-liveness-stale-no-window");
    h.inject_ipc(HostRequest::GetPaneState {
        pane_id,
        response_file: no_window_response.clone(),
        stale_after_secs: None,
        capture_lines: None,
    });
    h.run_hidden_frames(1);
    assert!(
        crate::testing::reply::json(&no_window_response)["stale_claim"].is_null(),
        "no --stale-after given must never invent a default window"
    );

    let stale_response = crate::testing::reply::expect("pane-liveness-stale-window-exceeded");
    h.inject_ipc(HostRequest::GetPaneState {
        pane_id,
        response_file: stale_response.clone(),
        stale_after_secs: Some(60),
        capture_lines: None,
    });
    h.run_hidden_frames(1);
    let response = crate::testing::reply::json(&stale_response);
    assert_eq!(response["stale_claim"]["stale_after_seconds"], 60);
    assert!(
        response["stale_claim"]["idle_seconds"]
            .as_u64()
            .unwrap_or(0)
            >= 600,
        "response={response}"
    );
}
