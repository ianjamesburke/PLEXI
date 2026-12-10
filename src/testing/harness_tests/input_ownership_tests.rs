use super::*;

#[test]
fn context_1041_parked_rename_releases_input() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1041, tmp.path());
    h.app.sidebar_visible = true;
    h.app.open_context_rename(1);
    h.run_frames(2);
    h.app.park_context(1);
    h.run_frames(2);
    assert!(
        h.app.context_rename.is_none(),
        "parking hides the editor and must cancel rename"
    );
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_direct_router_navigation_releases_rename_input() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    push_secondary_context(&mut h, 900_1044, tmp.path());
    h.app.open_context_rename(0);
    h.run_frames(2);
    h.app.router.set_active(1);
    h.run_frames(1);
    assert!(
        h.app.context_rename.is_none(),
        "direct navigation must cancel rename before routing input"
    );
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_pane_rename_cannot_replace_context_draft() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.app.open_context_rename(0);
    h.app.context_rename.as_mut().unwrap().buffer = "context draft".into();
    h.app.open_rename_for_focused();
    assert_ne!(h.app.rename_buffer, "context draft");
    h.app.commit_context_rename();
    assert_eq!(h.app.router.get(0).name.to_string(), "context draft");
}

#[test]
fn context_1041_target_identity_survives_reorder_and_missing_target_cancels() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1045, tmp.path());
    h.app.open_context_rename(1);
    h.app.context_rename.as_mut().unwrap().buffer = "target".into();
    h.app.router.apply_order(&[1, 0]);
    h.app.commit_context_rename();
    let target = h.app.router.position(|c| c.context_id == 900_1045).unwrap();
    assert_eq!(h.app.router.get(target).name.to_string(), "target");
    h.app.open_context_rename(target);
    h.app.router.remove_at(target);
    h.run_frames(1);
    assert!(h.app.context_rename.is_none());
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_unpark_cancels_rename_and_returns_input() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1046, tmp.path());
    h.app.park_context(1);
    h.app.open_context_rename(0);
    h.app.unpark_context(1);
    h.run_frames(1);
    assert!(h.app.context_rename.is_none());
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_after_focus_loss_and_cancel_keys_reach_pane() {
    let tmp = tempfile::tempdir().unwrap();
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
    h.app.open_context_rename(0);
    h.run_frames(2);
    run_blurred_frames(&mut h, 1);
    frame_with_events(
        &mut h,
        vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    frame_with_events(
        &mut h,
        vec![egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .unwrap();
    assert_ne!(state["received"], serde_json::json!([] as [&str; 0]));
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_rename_switch_cancel_commit_and_remove() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1043, tmp.path());
    h.app.sidebar_visible = true;
    h.app.open_context_rename(1);
    h.run_frames(2);
    assert_eq!(
        h.app.focus_stack.top().as_ref(),
        Some(&crate::app::FocusKind::ContextRename)
    );
    h.app.switch_workspace(1);
    assert!(h.app.context_rename.is_none());
    assert!(!h.app.input_captured_by_overlay());
    h.app.open_context_rename(1);
    h.app.context_rename.as_mut().unwrap().buffer = "changed".into();
    h.run_frames(2);
    frame_with_events(
        &mut h,
        vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_ne!(h.app.router.get(1).name.to_string(), "changed");
    h.app.open_context_rename(1);
    h.app.context_rename.as_mut().unwrap().buffer = "changed".into();
    h.run_frames(2);
    frame_with_events(
        &mut h,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_eq!(h.app.router.get(1).name.to_string(), "changed");
    h.app.open_context_rename(1);
    h.app.delete_context(1);
    assert!(h.app.context_rename.is_none());
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_backspace_does_not_delete_blank_context() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1042, tmp.path());
    h.app.switch_workspace(1);
    h.run_frames(2);
    for _ in 0..3 {
        frame_with_events(
            &mut h,
            vec![egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        frame_with_events(
            &mut h,
            vec![egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
    }
    assert_eq!(h.app.router.len(), 2, "backspace must not remove a context");
}

/// Host focus can move before the frame's egui pass (keyboard pane nav,
/// `focus_pane`). The editor used to insert `Event::Text` whenever its
/// widget id still held egui focus, which the reconciler only updates at
/// the end of the frame. Keystrokes on that switch frame landed in the
/// editor the user had just left.
#[test]
fn text_on_the_pane_switch_frame_does_not_reach_the_editor() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let editor = open_focused_note(&mut h, tmp.path(), "keep");
    let other = h.add_test_pane();
    h.focus_pane(other);
    frame_with_events(&mut h, vec![egui::Event::Text("and now?".to_string())]);
    assert_eq!(
        note_semantics(&h, editor)["source_text"],
        "keep",
        "text on the frame host focus leaves the editor must not change the document"
    );
}

/// After the switch frame has settled, typed text goes to the assistant
/// composer and the unfocused editor stays unchanged. The 2s gap in the
/// 2026-10-08 dogfood (file mtime vs assistant send) matches the editor's
/// autosave debounce, not a multi-frame leak after focus has moved.
#[test]
fn typing_in_assistant_leaves_unfocused_text_editor_unchanged() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let editor = open_focused_note(&mut h, tmp.path(), "keep");
    let assistant = h.add_assistant_pane();
    h.focus_pane(assistant);
    h.run_frames(2);

    frame_with_events(&mut h, vec![egui::Event::Text("and now?".to_string())]);

    assert_eq!(
        note_semantics(&h, editor)["source_text"],
        "keep",
        "an unfocused editor must not receive keystrokes addressed to the assistant"
    );
    assert_eq!(
        h.assistant_mut(assistant).model.composer,
        "and now?",
        "the focused assistant composer still receives the typed text"
    );
}

/// Typing while pane A is active must leave pane B's assistant composer
/// unchanged. Before stint 0429 the composer claimed egui focus when active
/// and nothing surrendered it on deactivation, so the stale focus kept
/// consuming Text events for an inactive pane.
#[test]
fn typing_while_pane_a_active_leaves_inactive_assistant_composer_unchanged() {
    let mut h = HostHarness::new();
    let pane_a = h.add_test_pane();
    let pane_b = h.add_assistant_pane();

    // Activate the assistant so its composer takes egui focus.
    h.focus_pane(pane_b);
    h.run_frames(2);

    // Switch host focus to pane A and let the frame settle — the reconciler
    // must project the ownership change onto egui focus here.
    h.focus_pane(pane_a);
    h.run_frames(1);

    frame_with_events(&mut h, vec![egui::Event::Text("x".to_string())]);

    assert_eq!(
        h.assistant_mut(pane_b).model.composer,
        "",
        "text typed while pane A is active must not reach pane B's composer"
    );
}

/// Enter must never submit an inactive assistant. Before stint 0429 the
/// composer's stale egui focus passed the `has_focus` submit gate even when
/// its pane was not the active pane.
#[test]
fn enter_never_submits_inactive_assistant() {
    let mut h = HostHarness::new();
    let pane_a = h.add_test_pane();
    let pane_b = h.add_assistant_pane();

    h.focus_pane(pane_b);
    h.run_frames(2);
    h.assistant_mut(pane_b).model.composer = "draft message".to_string();

    h.focus_pane(pane_a);
    h.run_frames(1);

    let turns_before = h.assistant_mut(pane_b).model.turns.len();
    frame_with_events(
        &mut h,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );

    let assistant = h.assistant_mut(pane_b);
    assert_eq!(
        assistant.model.turns.len(),
        turns_before,
        "Enter while pane A is active must not submit pane B's assistant"
    );
    assert_eq!(
        assistant.model.composer, "draft message",
        "the inactive assistant's draft must survive an Enter in another pane"
    );
}

/// Sanity: the active assistant still receives typed text (the reconciler
/// grants its composer focus as the input owner's default surface).
#[test]
fn active_assistant_composer_receives_typed_text() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    let pane_b = h.add_assistant_pane();

    h.focus_pane(pane_b);
    h.run_frames(2);

    frame_with_events(&mut h, vec![egui::Event::Text("hi".to_string())]);

    assert_eq!(
        h.assistant_mut(pane_b).model.composer,
        "hi",
        "the active assistant's composer must receive typed text"
    );
}

/// Synthetic text injection (`plexi pane send`, drive-host, harness) arrives
/// while the OS window is blurred — the CLI issuing it runs in another
/// window. OS blur must not un-own the composer: egui focus stays projected
/// from host pane focus, so the injected Text event still lands. Regression
/// (PR #2421 tester): the reconciler treated `OsUnfocused` as "no owner",
/// surrendered the composer, and every pane-send into an assistant dropped.
#[test]
fn blurred_window_still_delivers_injected_text_to_active_composer() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    let pane_b = h.add_assistant_pane();

    h.focus_pane(pane_b);
    h.run_frames(2);

    // Blur the OS window and let a frame settle — the composer must keep
    // egui focus through the blur.
    let mut blurred = egui::RawInput::default();
    blurred
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .focused = Some(false);
    h.frame(blurred.clone());

    // Inject text the way `SendToPane` does, still blurred.
    let mut with_text = blurred;
    with_text.events.push(egui::Event::Text("hi".to_string()));
    h.frame(with_text);

    assert_eq!(
        h.assistant_mut(pane_b).model.composer,
        "hi",
        "pane-send text must reach the active composer while the window is blurred"
    );
}

/// Overlay-over-pane ownership: while the command palette is open, the
/// palette search field owns egui focus even though a pane is host-focused;
/// closing the palette hands focus ownership back to the pane's surface.
#[test]
fn command_palette_owns_focus_over_focused_assistant_pane() {
    let mut h = HostHarness::new();
    let pane_b = h.add_assistant_pane();
    h.focus_pane(pane_b);
    h.run_frames(2);

    h.app.open_command_palette("");
    h.run_frames(2);

    assert_eq!(
        h.app.ctx.memory(|m| m.focused()),
        Some(egui::Id::new("palette_search")),
        "palette search must own egui focus while the palette is open"
    );

    // Typing goes to the palette, not the assistant composer underneath.
    frame_with_events(&mut h, vec![egui::Event::Text("q".to_string())]);
    assert_eq!(
        h.assistant_mut(pane_b).model.composer,
        "",
        "typed text must stay in the palette while it owns input"
    );
}

/// Derivation precedence for `InputOwner` (stint 0429):
/// OS focus > overlay surfaces > the focused pane.
#[test]
fn input_owner_precedence_os_overlay_pane() {
    use crate::app::input_owner::{InputOwner, OverlaySurface};

    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(1);

    let ctx = h.app.ctx.clone();
    assert_eq!(
        h.app.input_owner(&ctx),
        InputOwner::Pane(pane),
        "with no overlay, the focused pane owns input"
    );

    // Context rename outranks the pane.
    h.app.sidebar_visible = true;
    h.app.open_context_rename(0);
    assert_eq!(
        h.app.input_owner(&ctx),
        InputOwner::Overlay(OverlaySurface::Layer(crate::app::FocusKind::ContextRename)),
        "the context rename overlay owns input over the focused pane"
    );

    // A later modal focus layer outranks context rename.
    h.app
        .push_focus_layer(crate::app::FocusKind::CommandPalette);
    assert_eq!(
        h.app.input_owner(&ctx),
        InputOwner::Overlay(OverlaySurface::Layer(crate::app::FocusKind::CommandPalette)),
        "the focus-stack top owns input"
    );
    h.app.cancel_context_rename("test");
    h.app
        .pop_focus_layer(&crate::app::FocusKind::CommandPalette);

    // An unfocused OS window outranks everything.
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        ..Default::default()
    };
    raw.viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .focused = Some(false);
    h.frame(raw);
    let ctx = h.app.ctx.clone();
    assert_eq!(
        h.app.input_owner(&ctx),
        InputOwner::OsUnfocused,
        "an unfocused OS window owns nothing"
    );
    assert_eq!(
        h.app.visual_owner_pane(),
        Some(pane),
        "a blurred window still paints the focused pane at full color"
    );
}

/// Typing into the context rename overlay must not reach the focused plugin
/// pane's `handle_key` — the editor is `InputOwner::Overlay(ContextRename)`,
/// so `dispatch_plugin_key_events` is gated off (stint 0429). Before, the keys
/// fed both the rename box and the plugin.
#[test]
fn sidebar_rename_keys_do_not_reach_focused_view_pane() {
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
    h.run_frames(1);

    h.app.sidebar_visible = true;
    h.app.open_context_rename(0);
    h.run_frames(1);

    frame_with_events(
        &mut h,
        vec![egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );

    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .expect("burst probe state");
    assert_eq!(
        state["received"],
        serde_json::json!([] as [&str; 0]),
        "keys typed during context rename must not reach the focused view pane"
    );
}

#[test]
fn notification_modal_keys_do_not_reach_focused_view_pane() {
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
    h.app.enqueue_ask(
        "input-key-capture",
        pane_id,
        "git push --force",
        1000,
        Vec::new(),
    );
    h.app.open_decision_overlay_for_ask("input-key-capture");
    h.run_frames(1);
    frame_with_events(
        &mut h,
        vec![
            egui::Event::Text("typed into modal".into()),
            egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    let state = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.serialize_state())
        .expect("burst probe state");
    assert_eq!(state["received"], serde_json::json!([] as [&str; 0]));
    assert_eq!(state["text"], serde_json::json!([] as [&str; 0]));
}
