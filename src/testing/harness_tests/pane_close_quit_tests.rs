use super::*;

#[test]
fn pane_close_keys_keep_host_and_restore_zoom() {
    let mut h = HostHarness::new();
    h.app.config.confirm_close = Some(false);
    let first = h.add_test_pane();
    let second = h.add_test_pane();
    let win = &mut h.app.windows[0];
    let tiles = win
        .tree
        .tiles
        .iter()
        .filter_map(|(id, tile)| matches!(tile, egui_tiles::Tile::Pane(_)).then_some(*id))
        .collect();
    win.tree.root = Some(win.tree.tiles.insert_horizontal_tile(tiles));
    h.focus_pane(second).run_frames(2);
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(h.app.windows[0].zoomed_pane.is_some());
    // Cmd+Shift+Enter is the zoom toggle: toggles zoom off without closing.
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(h.app.windows[0].zoomed_pane.is_none());
    assert!(
        h.app.windows[0].panes.contains_key(&second),
        "Cmd+Shift+Enter unzooms without closing"
    );
    // Re-zoom and verify Cmd+W closes the zoomed pane and clears zoom.
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(h.app.windows[0].zoomed_pane.is_some());
    h.press_key(egui::Key::W, egui::Modifiers::COMMAND);
    assert!(h.app.windows[0].zoomed_pane.is_none());
    assert!(!h.app.windows[0].panes.contains_key(&second));
    assert!(h.app.windows[0].panes.contains_key(&first));
    h.focus_pane(first);
    h.frame(egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::W,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }],
        ..Default::default()
    });
    h.app.config.confirm_close = Some(false);
    h.press_key(egui::Key::W, egui::Modifiers::COMMAND);
    assert_eq!(h.app.windows.len(), 1);
    assert!(h.app.windows[0].panes.is_empty());
    assert!(!h.app.quit_coordinator.is_active());
}

#[test]
fn zoom_cmd_enter_and_cli_toggle_both_ways_and_bare_escape_passes_through_without_unzooming() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    h.run_frames(2);
    assert_eq!(h.pane_count(), 2);
    assert!(h.app.windows[0].zoomed_pane.is_none());

    // 1. Cmd+Shift+Enter zooms in on the focused terminal pane, and Cmd+Shift+Enter again zooms out.
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(
        h.app.windows[0].zoomed_pane.is_some(),
        "Cmd+Shift+Enter must zoom in on the focused terminal pane"
    );
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(
        h.app.windows[0].zoomed_pane.is_none(),
        "Cmd+Shift+Enter again must zoom out from the zoomed terminal pane"
    );

    // 2. `pane zoom` CLI (`HostRequest::PaneZoom`) toggles both ways.
    let zoom_resp = tempfile::NamedTempFile::new().unwrap();
    h.inject_ipc(plexi_protocol::HostRequest::PaneZoom {
        pane_id: term,
        response_file: zoom_resp.path().to_string_lossy().into_owned(),
    });
    h.run_frames(1);
    assert!(
        h.app.windows[0].zoomed_pane.is_some(),
        "pane zoom must zoom in when unzoomed"
    );
    h.inject_ipc(plexi_protocol::HostRequest::PaneZoom {
        pane_id: term,
        response_file: zoom_resp.path().to_string_lossy().into_owned(),
    });
    h.run_frames(1);
    assert!(
        h.app.windows[0].zoomed_pane.is_none(),
        "pane zoom must zoom out when already zoomed"
    );

    // 3. With the terminal pane zoomed, bare Esc reaches the PTY and the pane stays zoomed.
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(h.app.windows[0].zoomed_pane.is_some());
    h.terminal_backend(term).enable_input_tap();
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    let tapped = h.terminal_backend(term).take_input_tap();
    assert!(
        tapped.contains(&0x1b),
        "bare Escape while zoomed must reach the terminal PTY; tapped={tapped:?}"
    );
    assert!(
        h.app.windows[0].zoomed_pane.is_some(),
        "bare Escape must NOT un-zoom a zoomed terminal pane"
    );
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(h.app.windows[0].zoomed_pane.is_none());

    // 4. With a view pane zoomed (`text-editor`), bare Esc reaches the plugin (`handle_key`,
    //    setting `input_released = true`) and the pane stays zoomed.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sample.toml");
    std::fs::write(&file, "a = 1\n").unwrap();
    h.app.open_config_in_editor(file.clone());
    let editor_id = h
        .app
        .find_open_text_editor_pane_any_window(&file)
        .expect("text-editor pane");
    h.focus_pane(editor_id).run_frames(2);
    assert!(
        !h.text_editor_mut(editor_id).is_input_released(),
        "editor starts in active edit mode before Escape"
    );
    // Zoom the editor pane via Cmd+Shift+Enter.
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(
        h.app.windows[0].zoomed_pane.is_some(),
        "Cmd+Shift+Enter must zoom the focused view pane"
    );
    // Press bare Escape: reaches `TextEditorView::handle_key` (which releases edit mode to pane nav)
    // while keeping the pane zoomed and open!
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(
        h.text_editor_mut(editor_id).is_input_released(),
        "bare Escape on zoomed view pane must reach handle_key"
    );
    assert!(
        h.app.windows[0].zoomed_pane.is_some(),
        "bare Escape on zoomed view pane must keep the pane zoomed"
    );
    assert!(
        h.app.windows[0].panes.contains_key(&editor_id),
        "view pane that consumed Escape must stay open"
    );
    // Cmd+Shift+Enter zooms the view pane back out.
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(
        h.app.windows[0].zoomed_pane.is_none(),
        "Cmd+Shift+Enter on zoomed view pane must zoom out"
    );
}

#[test]
fn working_agent_quit_requires_confirmation_and_cancel_preserves_panes() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let pane_count = h.pane_count();
    #[cfg(unix)]
    let child_pid = h.terminal_backend(pane).child_pid();
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .set_agent(Some(plexi_protocol::PaneAgentState {
            agent: "test-agent".into(),
            state: plexi_protocol::AgentState::Working,
            pane_id: pane,
            detail: None,
            session_id: None,
        }));
    assert!(!h.app.prepare_user_quit());
    assert!(h.app.confirm_close_wanted());
    h.run_frames(2);
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.confirm_close_wanted());
    assert!(!h.app.quit_coordinator.is_active());
    assert_eq!(h.pane_count(), pane_count);
    #[cfg(unix)]
    assert_eq!(
        unsafe { libc::kill(child_pid as i32, 0) },
        0,
        "Cancel keeps the agent process running"
    );
    assert!(h.app.windows[0].panes.contains_key(&pane));
}

#[test]
fn pane_close_chord_dismisses_modal_without_closing_pane() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane).run_frames(2);
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    assert!(h.app.command_palette_open());
    h.press_key(egui::Key::W, egui::Modifiers::COMMAND);
    assert!(!h.app.command_palette_open());
    assert!(h.app.windows[0].panes.contains_key(&pane));
    assert!(!h.app.confirm_close_wanted());
}

#[test]
fn pane_zoom_escape_still_reaches_terminal_pty() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let evidence = tempfile::tempdir().unwrap();
    // A real raw-mode alternate-screen program, not just a synthetic key tap.
    let script = r#"stty -echo -icanon min 1 time 0; printf '\033[?1049h'; touch "$1/ready"; dd bs=1 count=1 2>/dev/null | od -An -tx1 > "$1/key"; printf '\033[?1049l'; stty sane"#;
    let command = crate::host::shell::shell_join(&[
        "/bin/sh".into(),
        "-c".into(),
        script.into(),
        "plexi-escape-test".into(),
        evidence.path().display().to_string(),
    ]);
    h.terminal_backend(pane)
        .process_command(egui_term::BackendCommand::Write(
            format!("{command}\n").into_bytes(),
        ));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !evidence.path().join("ready").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "raw-mode fixture did not start"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert!(h.app.windows[0].zoomed_pane.is_some());
    h.terminal_backend(pane).enable_input_tap();
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(
        h.app.windows[0].zoomed_pane.is_some(),
        "bare Escape while zoomed must reach the PTY without un-zooming (stint 0898)"
    );
    assert_eq!(h.terminal_backend(pane).take_input_tap(), b"\x1b");
    loop {
        if std::fs::read_to_string(evidence.path().join("key")).is_ok_and(|key| key.trim() == "1b")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "TUI did not receive Escape"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn working_agent_window_close_and_keyboard_quit_share_confirmation() {
    for window_close in [true, false] {
        let mut h = HostHarness::new();
        let pane = h.add_test_pane();
        h.app.windows[0]
            .panes
            .get_mut(&pane)
            .unwrap()
            .set_agent(Some(plexi_protocol::PaneAgentState {
                pane_id: pane,
                agent: "codex".into(),
                state: plexi_protocol::AgentState::Working,
                detail: Some("Running tests".into()),
                session_id: None,
            }));
        h.app.config.confirm_quit = Some(false); // Working protection is unconditional.
        if window_close {
            let mut input = egui::RawInput::default();
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .events
                .push(egui::ViewportEvent::Close);
            h.frame(input);
        } else {
            h.press_key(egui::Key::Q, egui::Modifiers::COMMAND);
        }
        assert!(h.app.quit_coordinator.confirming_agents());
        assert!(!h.app.quit_coordinator.is_active());
        h.run_frames(2);
        h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(h.app.quit_coordinator.is_active());
        assert!(!h.app.quit_coordinator.confirming_agents());
    }
}

#[test]
fn agent_tool_call_protocol_accepts_blocking_and_async_requests() {
    for asynchronous in [false, true] {
        let request = serde_json::json!({
            "type": "agent_call", "role": "tester", "task": "Verify result",
            "asynchronous": asynchronous,
            "response_file": "/tmp/unused-agent-call-reply"
        });
        assert!(serde_json::from_value::<plexi_protocol::HostRequest>(request).is_ok());
    }
}

/// Stint 1521: the Close context dialog names a plugin view pane "Plugin",
/// the vocabulary after the apps-to-plugins rename.
#[test]
fn close_context_dialog_lists_a_plugin_view_as_plugin() {
    let mut h = HostHarness::new();
    h.add_test_pane();
    let context_id = h.app.router.active().context_id;
    let state = h.app.build_context_close_state(context_id);
    let kinds: Vec<&str> = state.items.iter().map(|item| item.kind).collect();
    assert!(kinds.contains(&"Plugin"), "dialog kinds: {kinds:?}");
    assert!(!kinds.contains(&"App"), "dialog kinds: {kinds:?}");
}
