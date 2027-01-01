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
fn pane_close_chord_dismisses_modal_without_closing_pane() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane).run_frames(2);
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    assert!(h.app.palette.is_some());
    h.press_key(egui::Key::W, egui::Modifiers::COMMAND);
    assert!(!h.app.palette.is_some());
    assert!(h.app.windows[0].panes.contains_key(&pane));
    assert!(!h.app.confirm_close_wanted());
}

#[cfg(unix)]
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


