use super::super::*;

#[test]
fn key_str_to_egui_raw_input_maps_named_keys_without_text() {
    let raw = key_str_to_egui_raw_input("enter").expect("enter must map");
    assert_eq!(raw.events.len(), 2, "named keys emit press and release");
    assert!(matches!(
        raw.events[0],
        egui::Event::Key {
            key: egui::Key::Enter,
            pressed: true,
            repeat: false,
            ..
        }
    ));
    assert!(matches!(
        raw.events[1],
        egui::Event::Key { pressed: false, .. }
    ));

    let raw = key_str_to_egui_raw_input("ArrowDown").expect("ArrowDown must map");
    assert!(matches!(
        raw.events[0],
        egui::Event::Key {
            key: egui::Key::ArrowDown,
            ..
        }
    ));
}

#[test]
fn key_str_to_egui_raw_input_emits_text_for_printable_chars() {
    let raw = key_str_to_egui_raw_input("a").expect("a must map");
    assert!(matches!(
        raw.events[0],
        egui::Event::Key {
            key: egui::Key::A,
            ..
        }
    ));
    assert!(
        matches!(&raw.events[1], egui::Event::Text(t) if t == "a"),
        "printable chars must also emit Text for search fields; got {:?}",
        raw.events
    );
    assert!(matches!(
        raw.events[2],
        egui::Event::Key { pressed: false, .. }
    ));

    let raw = key_str_to_egui_raw_input("space").expect("space must map");
    assert!(matches!(&raw.events[1], egui::Event::Text(t) if t == " "));
}

#[test]
fn clipboard_chord_matches_egui_winit_vocabulary() {
    let cmd = egui::Modifiers::COMMAND;
    assert_eq!(
        clipboard_chord(cmd, egui::Key::X),
        Some(ClipboardChord::Cut)
    );
    assert_eq!(
        clipboard_chord(cmd, egui::Key::C),
        Some(ClipboardChord::Copy)
    );
    assert_eq!(
        clipboard_chord(cmd, egui::Key::V),
        Some(ClipboardChord::Paste)
    );
    assert_eq!(clipboard_chord(cmd, egui::Key::A), None);
    assert_eq!(
        clipboard_chord(egui::Modifiers::default(), egui::Key::V),
        None,
        "bare v is ordinary typing, never a paste chord"
    );
}

#[test]
fn key_str_clipboard_chords_translate_like_physical_input() {
    // Physical cmd+c/cmd+x reach widgets as Copy/Cut events (egui-winit
    // translates before egui sees them); the synthetic path must match or
    // every text surface silently drops the replayed raw chord.
    let raw = key_str_to_egui_raw_input("cmd+c").expect("cmd+c must map");
    assert_eq!(raw.events, vec![egui::Event::Copy]);

    let raw = key_str_to_egui_raw_input("cmd+x").expect("cmd+x must map");
    assert_eq!(raw.events, vec![egui::Event::Cut]);

    // cmd+v reads the live system clipboard, so only assert the shape: never
    // raw Key/Text events, at most one Paste carrying the clipboard text.
    let raw = key_str_to_egui_raw_input("cmd+v").expect("cmd+v must map");
    assert!(raw.events.len() <= 1, "got {:?}", raw.events);
    assert!(
        raw.events
            .iter()
            .all(|e| matches!(e, egui::Event::Paste(_))),
        "cmd+v must translate to Paste, never raw Key events; got {:?}",
        raw.events
    );
}

#[test]
fn key_str_to_egui_raw_input_chords_set_modifiers_and_suppress_text() {
    // ctrl+b is a chord on every platform and a clipboard chord on none, so
    // it isolates the property under test: press + release, no Text.
    let raw = key_str_to_egui_raw_input("ctrl+b").expect("ctrl+b must map");
    assert!(raw.modifiers.ctrl);
    assert_eq!(
        raw.events.len(),
        2,
        "chord keys must not emit Text; got {:?}",
        raw.events
    );

    let raw = key_str_to_egui_raw_input("cmd+enter").expect("cmd+enter must map");
    assert!(raw.modifiers.command);
}

#[test]
fn ctrl_c_is_a_copy_chord_only_where_ctrl_is_the_command_modifier() {
    // egui's `command` modifier is cmd on macOS and ctrl everywhere else, and
    // egui-winit translates a physical command+c into `Event::Copy` before
    // egui sees it. The synthetic path mirrors that, so the same key string
    // legitimately produces different events per platform — assert the
    // divergence rather than letting one platform's shape look like a bug.
    let raw = key_str_to_egui_raw_input("ctrl+c").expect("ctrl+c must map");
    assert!(raw.modifiers.ctrl);
    if cfg!(target_os = "macos") {
        assert_eq!(
            raw.events.len(),
            2,
            "on macOS ctrl is not the command modifier, so ctrl+c stays a raw chord; got {:?}",
            raw.events
        );
    } else {
        assert_eq!(
            raw.events,
            vec![egui::Event::Copy],
            "off macOS ctrl IS the command modifier, so ctrl+c must translate like physical input"
        );
    }
}

#[test]
fn key_str_to_egui_raw_input_rejects_unmappable_strings() {
    assert!(key_str_to_egui_raw_input("notakey").is_none());
}

/// Stint 1096: the terminal vocabulary of `plexi pane key`, pinned at the
/// parser so each supported spelling and each rejection reason is explicit.
#[test]
fn key_str_to_pty_bytes_encodes_the_terminal_vocabulary() {
    for (key, expected) in [
        ("alt+m", b"\x1bm".as_slice()),
        ("option+m", b"\x1bm".as_slice()),
        ("alt+M", b"\x1bM".as_slice()),
        ("alt++", b"\x1b+".as_slice()),
        ("alt+enter", b"\x1b\r".as_slice()),
        ("alt+escape", b"\x1b\x1b".as_slice()),
        ("ctrl+alt+c", b"\x1b\x03".as_slice()),
        ("control+c", b"\x03".as_slice()),
        ("ctrl+C", b"\x03".as_slice()),
        ("ctrl+space", b"\x00".as_slice()),
        ("ctrl+@", b"\x00".as_slice()),
        ("ctrl+\\", b"\x1c".as_slice()),
        ("ctrl+]", b"\x1d".as_slice()),
        ("ctrl+minus", b"\x1f".as_slice()),
        ("shift+tab", b"\x1b[Z".as_slice()),
        ("Return", b"\r".as_slice()),
        ("plus", b"+".as_slice()),
        ("minus", b"-".as_slice()),
        ("equals", b"=".as_slice()),
        ("+", b"+".as_slice()),
        ("Q", b"Q".as_slice()),
    ] {
        assert_eq!(
            key_str_to_pty_bytes(key).as_deref(),
            Ok(expected),
            "{key:?} must encode as {expected:?}"
        );
    }
}

#[test]
fn key_str_to_pty_bytes_rejects_with_a_reason_and_never_falls_back_to_text() {
    for (key, reason) in [
        ("alt+m+x", "unknown modifier \"m\""),
        ("ctrl+ctrl+c", "repeated modifier"),
        ("meta+c", "Cmd or Meta"),
        ("ctrl+shift+c", "ctrl+shift"),
        ("ctrl+tab", "ctrl applies only"),
        ("shift+enter", "shift+tab"),
        ("alt+left", "alt applies only"),
        ("alt+shift+tab", "alt applies only"),
        ("alt+", "no key after the modifiers"),
        ("++", "empty modifier"),
        ("pagedown", "unknown key name"),
    ] {
        let error = key_str_to_pty_bytes(key).expect_err(key);
        assert!(
            error.contains(reason) && error.contains("nothing was sent"),
            "{key:?} must be rejected for {reason:?}, got {error:?}"
        );
    }
}

#[test]
fn test_spawn_pane_targets_correct_window_with_from_pane_id() {
    let ctx = egui::Context::default();
    let ft = crate::platform::logging::new_frame_tick();
    let (mut app, _tx) = PlexiApp::new_for_test(ctx, ft);

    // Window 0 is created by new_for_test. Add a pane to it.
    let (tile_in_w0, pane_in_w0) = app.add_test_pane();
    app.windows[0].focused_pane = Some(tile_in_w0);

    // Add a second window and focus it.
    let ctx_id = app.router.active().context_id;
    app.windows.push(crate::host::context::Window {
        name: "Window 1".into(),
        path: crate::testing::scratch_context_root("context-2"),
        tree: egui_tiles::Tree::empty("w1"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: 2,
        context_id: ctx_id,
    });
    app.active_window = 1; // focus second window

    // Verify pane is in window 0's tree, not window 1's.
    assert!(app.windows[0].tree.tiles.find_pane(&pane_in_w0).is_some());
    assert!(app.windows[1].tree.tiles.find_pane(&pane_in_w0).is_none());

    // find_pane_in_any_window should locate it in window 0.
    let loc = app.find_pane_in_any_window(pane_in_w0);
    assert!(loc.is_some(), "pane should be found in any window");
    let (found_win_idx, found_tile) = loc.unwrap();
    assert_eq!(found_win_idx, 0, "pane should be in window 0");
    assert_eq!(found_tile, tile_in_w0);
}






















#[test]
fn displayed_version_is_build_info_not_profile_installed_tag() {
    let _h = crate::testing::HostHarness::new();
    std::fs::write(
        crate::config::config_dir().join("installed_tag"),
        "v999.0.0",
    )
    .unwrap();
    let (app, _ipc) = PlexiApp::new_for_test(
        egui::Context::default(),
        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    );
    assert_eq!(app.display_version, env!("PLEXI_VERSION_TEXT"));
    assert!(app
        .display_version
        .ends_with(&format!("({})", env!("PLEXI_SHORT_COMMIT"))));
    assert!(!app.display_version.contains("v999.0.0"));
}

#[test]
fn running_build_identity_is_available_while_hidden_and_ignores_profile_tag() {
    let mut h = crate::testing::HostHarness::new();
    std::fs::write(
        crate::config::config_dir().join("installed_tag"),
        "v999.0.0",
    )
    .unwrap();
    let reply = crate::testing::reply::expect("build");
    h.inject_ipc(plexi_protocol::HostRequest::GetBuildInfo {
        response_file: reply.clone(),
    });
    h.hidden_frame();
    let value: serde_json::Value = serde_json::from_str(&crate::testing::reply::text(&reply)).unwrap();
    assert_eq!(value["build_id"], env!("PLEXI_BUILD_ID"));
    assert_ne!(value["tag"], "v999.0.0");
}














