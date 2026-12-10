use super::*;

fn add_test_terminal_pane(
    h: &mut HostHarness,
    agent: Option<(&str, &str)>,
    parent_id: Option<u64>,
    spawned_by: Option<&str>,
) -> u64 {
    let id = h.app.host.alloc_pane_id();
    let mut term = crate::host::pane::TerminalPane::fixture(
        id,
        h.app.ctx.clone(),
        h.app.pty_event_tx.clone(),
        egui_term::BackendSettings {
            shell: "/bin/sh".into(),
            ..Default::default()
        },
        14.0,
    )
    .expect("create test terminal pane");
    if let Some((harness, role)) = agent {
        term.agent_harness = Some(harness.into());
        term.agent_role = Some(role.into());
        term.agent = Some(plexi_protocol::PaneAgentState {
            pane_id: id,
            state: plexi_protocol::AgentState::Idle,
            agent: harness.into(),
            detail: None,
            session_id: None,
        });
    }
    term.parent_pane_id = parent_id;
    term.spawned_by = spawned_by.map(str::to_string);
    let win = &mut h.app.windows[0];
    win.panes
        .insert(id, crate::host::pane::Pane::Terminal(Box::new(term)))
        .unwrap();
    let tile = win.tree.tiles.insert_pane(id);
    if win.tree.root().is_none() {
        win.tree.root = Some(tile);
    }
    id
}

/// Stint 1285 R6: the parent walk reads the typed spawner on both the
/// live branch and the restored-history branch. A pane spawner continues
/// to the recorded parent; a desktop, host, outside, queue or plugin
/// spawner ends the walk even when a parent id was recorded.
#[test]
fn find_parent_pane_id_reads_the_typed_spawner_live_and_restored() {
    let mut h = HostHarness::new();
    let parent = add_test_terminal_pane(&mut h, None, None, None);
    let cases = [
        (Some(format!("pane:{parent}")), Some(parent)),
        (Some("agent:boss".to_string()), Some(parent)),
        (Some("human".to_string()), None),
        (Some("system".to_string()), None),
        (Some("outside".to_string()), None),
        (Some("queue".to_string()), None),
        (Some(format!("plugin:{parent}")), None),
    ];
    for (spawned_by, expected) in &cases {
        let live = add_test_terminal_pane(
            &mut h,
            Some(("claude", "child")),
            Some(parent),
            spawned_by.as_deref(),
        );
        assert_eq!(
            h.app.find_parent_pane_id(live),
            *expected,
            "live {spawned_by:?}"
        );
    }
    for (index, (spawned_by, expected)) in cases.iter().enumerate() {
        let pane_id = 900_000 + index as u64;
        let record: crate::workspace::AgentHistoryRecord =
            serde_json::from_value(serde_json::json!({
                "run_id": format!("run-{index}"),
                "pane_id": pane_id,
                "context_id": 1,
                "context_name": "c",
                "parent_pane_id": parent,
                "spawned_by": spawned_by,
                "harness": "claude",
                "cwd": "/tmp",
                "last_state": "completed",
                "closed_at": 1,
            }))
            .unwrap();
        h.app.fleet_history.borrow_mut().push(record);
        assert_eq!(
            h.app.find_parent_pane_id(pane_id),
            *expected,
            "restored {spawned_by:?}"
        );
    }
}

#[test]
fn attention_result_nav_live_parent_with_closed_child() {
    let mut h = HostHarness::new();
    let p_parent = add_test_terminal_pane(&mut h, Some(("claude", "lead")), None, None);
    let p_child = add_test_terminal_pane(
        &mut h,
        Some(("claude", "worker")),
        Some(p_parent),
        Some("agent:lead"),
    );

    // Child records result
    h.app.record_child_agent_result(
        Some(p_parent),
        crate::workspace::QueuedChildResult {
            child_pane_id: p_child,
            child_agent: "worker".into(),
            status: "completed".into(),
            summary: Some("subtask finished".into()),
            result_json: "{}".into(),
            finished_at_epoch_secs: 1000,
        },
    );

    // Child pane is closed
    h.app.close_pane_by_id(p_child);
    assert!(h.app.find_pane_in_any_window(p_child).is_none());

    h.app.sync_attention_queue();
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|b| b.pane_id == p_child)
        .expect("child result present in attention queue")
        .clone();

    assert_eq!(bar.pane_name, "worker");
    assert_eq!(bar.summary, "subtask finished");

    // Destination must resolve to live parent
    let dest = h.app.resolve_attention_destination(&bar);
    assert_eq!(dest, AttentionDestination::LiveParent(p_parent));

    // Enter activation jumps to parent
    h.app.toggle_attention_queue_list();
    assert!(h.app.attention_queue.open);
    h.app.attention_queue.selected_bar_id = Some(bar.id.clone());

    let mut enter_input = PlexiInput::synthetic(
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    let disp = h.app.handle_attention_queue_list_input(&mut enter_input);
    assert!(matches!(disp, KeyDisposition::Consumed));
    assert!(!h.app.attention_queue.open);
    assert_eq!(h.app.active_focused_pane_id(), Some(p_parent));

    // Result remains reachable in the queue
    h.app.sync_attention_queue();
    assert!(
        h.app
            .attention_queue
            .items
            .iter()
            .any(|b| b.pane_id == p_child),
        "child result must remain reachable in the queue"
    );
}

#[test]
fn attention_result_nav_human_started_live_and_closed() {
    let mut h = HostHarness::new();
    let p_child = add_test_terminal_pane(&mut h, Some(("claude", "solo")), None, Some("human"));

    h.app.record_child_agent_result(
        None,
        crate::workspace::QueuedChildResult {
            child_pane_id: p_child,
            child_agent: "solo".into(),
            status: "completed".into(),
            summary: Some("solo done".into()),
            result_json: "{}".into(),
            finished_at_epoch_secs: 1000,
        },
    );

    h.app.sync_attention_queue();
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|b| b.pane_id == p_child)
        .unwrap()
        .clone();

    // 1. Live child: falls back to SourcePane
    let dest_live = h.app.resolve_attention_destination(&bar);
    assert_eq!(dest_live, AttentionDestination::SourcePane(p_child));

    // 2. Closed child: falls back to ResultArtifact
    h.app.close_pane_by_id(p_child);
    let dest_closed = h.app.resolve_attention_destination(&bar);
    match dest_closed {
        AttentionDestination::ResultArtifact(ref path) => {
            assert!(path.ends_with("RESULT.md"));
            assert!(
                !path.exists(),
                "resolving a destination must not create a result artifact"
            );
        }
        other => panic!("expected ResultArtifact, got {other:?}"),
    }

    // Activation opens text-editor viewer pane
    h.app.activate_attention_bar(&bar);
    match dest_closed {
        AttentionDestination::ResultArtifact(ref path) => {
            assert!(
                path.is_file(),
                "opening the fallback artifact must synthesize it only on activation"
            );
        }
        _ => unreachable!("checked ResultArtifact above"),
    }
    assert!(
        h.app.windows.iter().flat_map(|w| w.panes.values()).any(
            |p| matches!(p, crate::host::pane::Pane::View(app) if app.manifest_id == "text-editor")
        ),
        "activating closed human-started result must open text-editor"
    );
}

#[test]
fn attention_result_nav_absent_parent_and_non_agent_parent() {
    let mut h = HostHarness::new();
    // Case A: Absent parent
    let p_parent = add_test_terminal_pane(&mut h, Some(("claude", "lead")), None, None);
    let p_child = add_test_terminal_pane(
        &mut h,
        Some(("claude", "child_a")),
        Some(p_parent),
        Some("agent:lead"),
    );
    h.app.record_child_agent_result(
        Some(p_parent),
        crate::workspace::QueuedChildResult {
            child_pane_id: p_child,
            child_agent: "child_a".into(),
            status: "completed".into(),
            summary: Some("done a".into()),
            result_json: "{}".into(),
            finished_at_epoch_secs: 1000,
        },
    );
    // Both parent and child close
    h.app.close_pane_by_id(p_parent);
    h.app.close_pane_by_id(p_child);
    h.app.sync_attention_queue();
    let bar_a = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|b| b.pane_id == p_child)
        .unwrap()
        .clone();
    let dest_a = h.app.resolve_attention_destination(&bar_a);
    assert!(matches!(dest_a, AttentionDestination::ResultArtifact(_)));

    // Case B: Non-agent parent (terminal with no agent harness/role)
    let p_shell = add_test_terminal_pane(&mut h, None, None, None);
    let p_child_b = add_test_terminal_pane(
        &mut h,
        Some(("claude", "child_b")),
        Some(p_shell),
        Some("agent:shell"),
    );
    h.app.record_child_agent_result(
        Some(p_shell),
        crate::workspace::QueuedChildResult {
            child_pane_id: p_child_b,
            child_agent: "child_b".into(),
            status: "completed".into(),
            summary: Some("done b".into()),
            result_json: "{}".into(),
            finished_at_epoch_secs: 1000,
        },
    );
    h.app.close_pane_by_id(p_child_b);
    h.app.sync_attention_queue();
    let bar_b = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|b| b.pane_id == p_child_b)
        .unwrap()
        .clone();
    assert_eq!(h.app.find_parent_pane_id(p_child_b), Some(p_shell));
    let (parent_window, _) = h
        .app
        .find_pane_in_any_window(p_shell)
        .expect("live non-agent parent");
    assert!(
        !h.app.windows[parent_window]
            .panes
            .get(&p_shell)
            .expect("live non-agent parent pane")
            .is_agent_pane(),
        "the parent branch must be reached and reject a live non-agent pane"
    );
    let dest_b = h.app.resolve_attention_destination(&bar_b);
    assert!(matches!(dest_b, AttentionDestination::ResultArtifact(_)));
}

#[test]
fn attention_result_nav_enter_preserves_ask_overlay() {
    let mut h = HostHarness::new();
    let p_parent = add_test_terminal_pane(&mut h, Some(("claude", "lead")), None, None);
    let p_child = add_test_terminal_pane(
        &mut h,
        Some(("claude", "child")),
        Some(p_parent),
        Some("agent:lead"),
    );
    h.app.record_child_agent_result(
        Some(p_parent),
        crate::workspace::QueuedChildResult {
            child_pane_id: p_child,
            child_agent: "child".into(),
            status: "completed".into(),
            summary: Some("done".into()),
            result_json: "{}".into(),
            finished_at_epoch_secs: 1000,
        },
    );
    h.app.close_pane_by_id(p_child);

    // Also add an ask
    let p_ask = h.add_test_pane();
    h.app
        .enqueue_ask("ask-test", p_ask, "cargo test", 500, Vec::new());

    h.app.sync_attention_queue();
    let bar_res = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|b| b.pane_id == p_child)
        .unwrap()
        .clone();
    let bar_ask = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|b| b.id == "ask-test")
        .unwrap()
        .clone();

    // 1. Enter drives the real queue activation path to the live parent.
    h.app.toggle_attention_queue_list();
    h.app.attention_queue.selected_bar_id = Some(bar_res.id.clone());
    let mut enter_input = PlexiInput::synthetic(
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert!(matches!(
        h.app.handle_attention_queue_list_input(&mut enter_input),
        KeyDisposition::Consumed
    ));
    assert_eq!(h.app.active_focused_pane_id(), Some(p_parent));

    // 2. Ask overlay semantics stay on the shared activation helper.
    let dest_ask = h.app.resolve_attention_destination(&bar_ask);
    assert_eq!(
        dest_ask,
        AttentionDestination::DecisionOverlay("ask-test".into())
    );
    h.app.activate_attention_bar(&bar_ask);
    assert_eq!(h.app.active_focused_pane_id(), Some(p_parent));
    assert!(h.app.attention_queue.decision_overlay.is_some());
    assert_eq!(
        h.app
            .attention_queue
            .decision_overlay
            .as_ref()
            .unwrap()
            .ask_id,
        "ask-test"
    );
}
