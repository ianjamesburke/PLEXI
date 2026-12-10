use super::*;

#[test]
fn notes_drop_uses_production_dispatch_and_exposes_semantic_rejection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let note = tmp.path().join("note.md");
    std::fs::write(&note, "hello").expect("seed note");
    let image = tmp.path().join("image.png");
    std::fs::write(&image, b"png fixture").expect("seed image");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new_for_test_note(note.clone())),
        crate::app::permissions::PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.run_frames(2);
    let response = crate::testing::reply::expect("notes-drop");
    h.inject_ipc(HostRequest::DropFile {
        pane_id,
        path_or_url: image.to_string_lossy().into_owned(),
        response_file: response.clone(),
    });
    h.run_frames(2);

    let response = crate::testing::reply::json(&response);
    assert!(response.get("ok").is_none());
    // 0478: drops are validated by decodable content — fake PNG bytes reject.
    assert!(response["error"]
        .as_str()
        .is_some_and(|error| error.contains("not a decodable image")));
    let app = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .expect("notes pane");
    let state = app.runtime.semantic_details().expect("notes semantics");
    assert_eq!(state["kind"], "notes_editor");
    assert_eq!(state["source_text"], "hello");
    assert_eq!(state["last_drop_result"]["result"], "rejected");
    assert!(!tmp.path().join("assets").exists());
}

/// `plexi pane click` on a builtin (egui-widget) pane must deliver a genuine
/// pointer press/release into the production pass — nothing on the builtin
/// render path consumes `PendingPaneClick`, so queuing one there silently
/// drops the click (the pre-0474-fix failure mode: click never moved the
/// Notes caret).
#[test]
fn click_pane_moves_notes_caret_through_real_pointer_events() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let note = tmp.path().join("note.md");
    let body: String = (0..40).map(|i| format!("line number {i}\n")).collect();
    std::fs::write(&note, &body).expect("seed note");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new_for_test_note(note)),
        crate::app::permissions::PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.run_frames(2);

    let response = crate::testing::reply::expect("notes-click");
    h.inject_click(pane_id, 60.0, 120.0, "left", Some(response.clone()));
    h.run_frames(1);
    assert!(
        h.app.pending_pane_inputs.contains_key(&pane_id),
        "builtin pane click must queue real pointer events for the pre-pass raw-input merge"
    );
    assert!(
        !h.app.pending_pane_clicks.contains_key(&pane_id),
        "builtin panes have no PendingPaneClick consumer; queuing one drops the click"
    );
    h.run_frames(2);

    assert_eq!(crate::testing::reply::json(&response)["ok"], true);
    let app = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .expect("notes pane");
    let state = app.runtime.semantic_details().expect("notes semantics");
    let caret = state["caret"].as_u64().expect("caret offset");
    assert!(
        caret > 0,
        "a click inside the document must move the caret off offset 0; state={state}"
    );
}

#[test]
fn drop_rejects_apps_without_a_production_handler_observably() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    h.run_frames(2);
    let response = crate::testing::reply::expect("drop-rejected");
    h.inject_ipc(HostRequest::DropFile {
        pane_id,
        path_or_url: "https://example.com/image.png".to_string(),
        response_file: response.clone(),
    });
    h.run_frames(1);
    assert!(crate::testing::reply::json(&response)["error"]
        .as_str()
        .unwrap()
        .contains("does not accept"));
}

#[test]
fn send_to_view_pane_injects_text_through_focused_render_input() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::<TextInputProbe>::default(),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.run_frames(2);
    let response_file = crate::testing::reply::expect("send-text");

    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::SendToPane {
            generated_operation_id: false,
            paste: false,
            pane_id,
            text: "/settings".to_string(),
            submit: false,
            response_file: Some(response_file.clone()),
            operation_id: None,
        },
    );
    assert_eq!(
        h.app.pending_pane_inputs.get(&pane_id).map_or(0, Vec::len),
        1,
        "IPC text must remain queued until the target pane's production render"
    );
    h.run_frames(1);

    assert!(
        !h.app.pending_pane_inputs.contains_key(&pane_id),
        "target render must consume its queued IPC input exactly once"
    );

    assert_eq!(crate::testing::reply::json(&response_file)["ok"], true);
    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .expect("probe state");
    assert_eq!(state["text"], "/settings");

    let key_response = crate::testing::reply::expect("key-enter");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "enter".to_string(),
        response_file: Some(key_response.clone()),
    });
    h.run_frames(2);

    let response = crate::testing::reply::json(&key_response);
    assert_eq!(response["ok"], true);
    assert_eq!(response["disposition"], "passthrough");
    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .expect("probe state after Enter");
    assert_eq!(state["enter_handled"], true);
    assert_eq!(state["enter_rendered"], true);
}

#[test]
fn consumed_native_key_is_not_replayed_into_render_input() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(TextInputProbe {
            consume_enter: true,
            ..Default::default()
        }),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.run_frames(2);
    let response_file = crate::testing::reply::expect("consumed-enter");

    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "enter".to_string(),
        response_file: Some(response_file.clone()),
    });
    h.run_frames(1);

    let response = crate::testing::reply::json(&response_file);
    assert_eq!(response["disposition"], "consumed");
    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .expect("consuming probe state");
    assert_eq!(state["enter_handled"], true);
    assert_eq!(state["enter_rendered"], false);
}

#[test]
fn rapid_pane_key_burst_delivers_every_press_in_order() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::<KeyBurstProbe>::default(),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.run_frames(2);

    let intended = [
        "right", "down", "left", "up", "right", "right", "down", "left",
    ];
    for (index, key) in intended.iter().enumerate() {
        h.inject_ipc(HostRequest::KeyPane {
            pane_id,
            key: (*key).to_string(),
            response_file: Some(crate::testing::reply::expect(&format!("rapid-key-{index}"))),
        });
    }
    h.run_frames(1);

    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .expect("burst probe state");
    assert_eq!(state["received"], serde_json::json!(intended));
}

/// Stint 0387: a real keyboard event injected via `RawInput` must reach the
/// focused view pane's `handle_key` through the migrated `PlexiInput`
/// ownership-transfer router in `dispatch_plugin_key_events` — not just the
/// synthesized `plexi pane key` IPC path. Proves the plugin-dispatch migration is
/// wired into the live frame, reading the frame's owned buffer.
#[test]
fn raw_key_event_reaches_focused_view_via_router() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::<TextInputProbe>::default(),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.focus_pane(pane_id);
    h.run_frames(2);

    // Drive a genuine Enter key event through a real frame's RawInput.
    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events: vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    });

    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .expect("probe state after Enter");
    assert_eq!(
        state["enter_handled"], true,
        "RawInput Enter must reach handle_key through the ownership router"
    );
}

/// Host command chords are a higher input layer tha plugin shortcuts. A single
/// Cmd+D may split the focused pane, but its `D` edge must already be gone when
/// the focused plugin's raw-key handler runs. Before stint 0692 plugin dispatch ran
/// before `poll_actions`, so the probe observed `d` as well as the host action.
#[test]
fn host_command_chord_is_removed_before_focused_view_dispatch() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::<KeyBurstProbe>::default(),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.focus_pane(pane_id);
    h.run_frames(2);

    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        modifiers: egui::Modifiers::COMMAND,
        events: vec![egui::Event::Key {
            key: egui::Key::D,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }],
        ..Default::default()
    });

    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .expect("command-chord probe state");
    assert_eq!(
        state["received"],
        serde_json::json!([] as [&str; 0]),
        "host command chords must never leak into a plugin's bare-key shortcuts"
    );
}

/// Releasing Command before the chord key must not turn the host-owned key-up
/// into an orphan bare release in the focused plugin.
#[test]
fn host_command_chord_owns_its_release_after_command_is_released_first() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::<KeyBurstProbe>::default(),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.focus_pane(pane_id);
    h.run_frames(2);

    // Cmd+B toggles host chrome without changing the focused pane.
    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        modifiers: egui::Modifiers::COMMAND,
        events: vec![egui::Event::Key {
            key: egui::Key::B,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }],
        ..Default::default()
    });
    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        modifiers: egui::Modifiers::NONE,
        events: vec![egui::Event::Key {
            key: egui::Key::B,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    });

    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .expect("command-chord probe state");
    assert_eq!(state["received"], serde_json::json!([] as [&str; 0]));
    assert_eq!(
        state["released"],
        serde_json::json!([] as [&str; 0]),
        "host chord release must stay owned after Command is released first"
    );
}
