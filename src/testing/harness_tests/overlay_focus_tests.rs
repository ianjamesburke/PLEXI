use super::*;

/// Regression guard for issue #1018: dismissing the command palette must
/// surrender egui focus from palette_search so AccessKit holds no stale
/// focused node ID after the widget is gone. Without the fix, the next
/// pane close triggers AccessKit's internal consistency check and panics.
#[test]
fn palette_close_surrenders_focus_before_pane_close() {
    let mut h = HostHarness::new();
    h.add_test_pane();

    // Open the palette — sync_command_palette_focus pushes the focus layer
    // and the per-frame code requests focus on palette_search.
    h.app.open_command_palette("");
    h.run_frames(3);

    // Dismiss the palette — sync_command_palette_focus must pop the layer
    // AND surrender palette_search focus so AccessKit has no stale node.
    h.app.close_command_palette();
    h.run_frames(2);

    // Close a pane — triggers the AccessKit consistency check that panicked
    // when palette_search focus was not surrendered. Passes if no panic.
    h.app.execute_close_pane();
    h.run_frames(1);
}

// -- Shell execution security (issue #1177) ───────────────────────────────

/// Regression guard: a plugin without `terminal.bindings` must never reach
/// the `sh -c` spawn in `StreamProcess`. The host must return
/// `StreamEnd { exit_code: 1 }` immediately and never spawn a subprocess.
///
/// This is the only plugin-reachable `sh -c` path in the codebase. Any future
/// plugin-reachable shell execution path must add a matching denial test here.
/// See `docs/security/shell-execution-inventory.md` for the full audit.

#[test]
fn notification_modal_handle_key_returns_consumed() {
    use crate::app::view_trait::KeyDisposition;
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    h.app
        .enqueue_ask("ask-1", pane_id, "rm -rf /tmp/foo", 1000, Vec::new());
    h.app.open_decision_overlay_for_ask("ask-1");
    let ctx = h.app.ctx.clone();
    let mut input = crate::app::input_router::PlexiInput::take_from(&ctx);
    let disposition = h.app.handle_decision_overlay_input(&mut input);
    assert_eq!(
        disposition,
        KeyDisposition::Consumed,
        "handle_decision_overlay_input must return Consumed"
    );
}

// -- Context root CWD resolution ------------------------------------------

/// Regression guard for #1534: `reset_active_context` (Cmd+N from welcome
/// screen) must use `cwd_for_welcome_tab()` — which checks the context root
/// — rather than hardcoding `home_dir()`.
#[test]
fn cwd_for_welcome_tab_returns_context_root_when_set() {
    // Any real directory proves the point, but it must be a *private* one:
    // `set_context_root` auto-inits a workspace, so rooting this at the
    // shared temp dir itself leaves a `/tmp/.plexi` behind on Linux and
    // every later `tempfile::tempdir()` inherits it as a workspace root.
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().to_path_buf();
    let mut h = HostHarness::new();
    h.app.set_context_root(root.clone(), None);
    assert_eq!(
        h.app.cwd_for_welcome_tab(),
        root,
        "cwd_for_welcome_tab must return the context root when one is set"
    );
}

/// A context is always anchored (stint 0651): with no explicit `set-root`,
/// the welcome tab opens at the context's creation-time root — never a panic,
/// never an arbitrary dir (regression lineage: #1534).
#[test]
fn cwd_for_welcome_tab_uses_creation_root_without_explicit_set_root() {
    let h = HostHarness::new();
    assert_eq!(
        h.app.cwd_for_welcome_tab(),
        h.app.router.active().root,
        "cwd_for_welcome_tab must return the context's anchor root"
    );
}

// -- Capability modal focus layer -----------------------------------------

/// Regression guard for #1596: Escape must reach the capability consent
/// modal and fire deny_once. Before the fix, `dispatch_plugin_key_events` ran
/// in step 3 of `update()`, the focused plugin consumed any key (returning
/// `consumed = true`), which caused the host to steal Escape from the
/// input state — the modal in step 4 saw nothing. After the fix the modal
/// renders in step 2 with exclusive keyboard ownership.
///
/// Observable invariants checked (all follow from a successful deny_once):
/// 1. `CapabilityModal` is on the focus stack while a prompt is queued.
/// 2. After Escape, `pending_prompts` is empty (prompt was popped).
/// 3. After Escape, `CapabilityModal` is removed from the focus stack
///    (sync_capability_modal_focus pops it when the queue drains).

#[test]
fn buried_stale_focus_layer_is_removed_by_sync() {
    use crate::app::FocusKind;

    let mut h = HostHarness::new();
    let pane = h.add_test_pane();

    // Push ConfirmClose by activating its source state and running sync.
    h.app.pane_close_dialog = Some(h.app.close_confirm_target_for(pane));
    h.app.sync_confirm_close_focus();
    assert!(
        h.app.focus_stack.contains(&FocusKind::ConfirmClose),
        "ConfirmClose must be pushed while a pane close is asked"
    );

    // Push CommandPalette on top — now ConfirmClose is buried.
    h.app.open_command_palette("");
    assert_eq!(
        h.app.focus_stack.top().as_ref(),
        Some(&FocusKind::CommandPalette),
        "CommandPalette must be at the top after its source state becomes true"
    );
    assert!(
        h.app.focus_stack.contains(&FocusKind::ConfirmClose),
        "ConfirmClose must still be in the stack (buried beneath CommandPalette)"
    );

    // Clear ConfirmClose source state — sync must remove the buried entry.
    h.app.pane_close_dialog = None;
    h.app.sync_confirm_close_focus();

    assert!(
        !h.app.focus_stack.contains(&FocusKind::ConfirmClose),
        "ConfirmClose must be removed from the stack even though CommandPalette was on top. \
         If this fails, sync_confirm_close_focus used pop_focus_layer (top-only) instead of retain."
    );

    // The layer that was on top must still be present — we only removed ConfirmClose.
    assert!(
        h.app.focus_stack.contains(&FocusKind::CommandPalette),
        "CommandPalette must remain in the stack after removing the buried ConfirmClose layer"
    );
}

// -- QuickNote paste (#1637) -----------------------------------------------

/// Regression guard for paste ownership over a zoomed pane.
#[test]
fn quick_note_paste_inserts_into_note_text_over_zoomed_pane() {
    let mut h = HostHarness::new();

    let pane = h.add_test_pane();
    zoom_focused_pane_through_shortcut(&mut h, pane);
    h.app.open_quick_note_modal();

    // Run two idle frames so the overlay and focus fully settle.
    h.run_frames(2);

    // Inject a paste event in the next frame.
    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events: vec![egui::Event::Paste("hello world".into())],
        ..Default::default()
    });

    assert_eq!(
        h.app.quick_note_text, "hello world",
        "Pasted text must appear in quick_note_text after a Paste event with QuickNote open"
    );
}

// A snippet expander can deliver all of its edits before the next UI pass.
#[test]
fn quick_note_backspaces_before_paste_replace_the_trigger() {
    let mut h = HostHarness::new();
    h.app.open_quick_note_modal();
    h.run_frames(2);
    h.frame(egui::RawInput {
        events: vec![egui::Event::Text("keep ;sig".into())],
        ..Default::default()
    });
    assert_eq!(h.app.quick_note_text, "keep ;sig");

    let mut events = Vec::new();
    for _ in 0..4 {
        for pressed in [true, false] {
            events.push(egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
    }
    events.push(egui::Event::Paste("expanded".into()));
    h.frame(egui::RawInput {
        events,
        ..Default::default()
    });

    assert_eq!(h.app.quick_note_text, "keep expanded");
}

/// After a paste event with QuickNote open, `quick_note_text` must be
/// updated AND the `Paste` event must not be present in the queue for
/// downstream readers (terminal backends, poll_actions).
#[test]
fn quick_note_paste_consumed_from_queue() {
    let mut h = HostHarness::new();

    h.app.push_focus_layer(crate::app::FocusKind::QuickNote);
    h.run_frames(2);

    // Inject paste + a non-input event that must survive.
    h.app.ctx.input_mut(|i| {
        i.events.push(egui::Event::Paste("test".into()));
        i.events
            .push(egui::Event::PointerMoved(egui::pos2(50.0, 50.0)));
    });

    // Run the overlay draw directly — draw_quick_note_modal consumes key events
    // via ctx.input_mut before the terminal backends run.
    let ctx = h.app.ctx.clone();
    h.app.draw_quick_note_modal(&ctx);

    assert_eq!(h.app.quick_note_text, "test");
    // Paste event must be gone.
    h.app.ctx.input(|i| {
        assert!(
            !i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))),
            "Paste event must be consumed before terminal backends see it"
        );
        // Non-input event must survive.
        assert!(
            i.events
                .iter()
                .any(|e| matches!(e, egui::Event::PointerMoved(_))),
            "Non-input events must not be drained"
        );
    });
}

/// The QuickNote editor must lay out with the configured shared font size,
/// rather than egui's default body style.
#[test]
fn quick_note_editor_galley_uses_configured_font_size() {
    let profile = tempfile::tempdir().expect("isolated config profile");
    let _profile_guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
    std::fs::write(crate::config::config_path(), "font_size = 27.0\n")
        .expect("write isolated config override");
    let config = crate::config::PlexiConfig::load();
    let ctx = egui::Context::default();
    let frame_tick = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (mut app, _mailbox) =
        crate::app::PlexiApp::new_for_test_with_config(ctx.clone(), frame_tick, config);
    use eframe::App as _;
    let _ = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        },
        |ui| {
            app.logic(ui.ctx(), &mut eframe::Frame::_new_kittest());
            app.ui(ui, &mut eframe::Frame::_new_kittest());
        },
    );

    let font = app.quick_note_font();
    let galley = app.ctx.fonts_mut(|fonts| {
        fonts.layout_no_wrap(
            "configured quick note".to_owned(),
            font.clone(),
            app.colors.text_primary,
        )
    });

    assert_eq!(font.size, 27.0);
    assert!(
        galley.rows[0].rect().height() >= 27.0,
        "QuickNote galley must use the configured 27pt font, got {:?}",
        galley.rows[0].rect()
    );
}

/// A real raw host drop while Cmd+0 QuickNote is focused stages the image,
/// persists it into the collection assets directory on save, and writes the
/// inbox-relative Markdown reference into the new note.
#[test]
fn quick_note_raw_image_drop_stages_and_persists_collection_asset_on_save() {
    let mut h = HostHarness::new();
    h.app.open_quick_note_modal();
    h.run_frames(2);

    let source =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/notes-drop.png");
    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        dropped_files: vec![egui::DroppedFile {
            path: Some(source),
            ..Default::default()
        }],
        ..Default::default()
    });

    assert_eq!(h.app.quick_note_attachments.len(), 1);
    let text = "image attached from QuickNote".to_string();
    h.app.quick_note_text = text.clone();
    assert!(h.app.commit_quick_note(&text));

    // A capture lands in the active context's tier, and a tier owns its own
    // flat `assets/` — so the reference is `assets/…`, not `../assets/…`, and the
    // attachment stays inside the context root.
    let tier = crate::notes::context_notes_dir(&h.app.router.active().root);
    let saved = std::fs::read_dir(&tier)
        .expect("QuickNote must create its tier")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "md"))
        .expect("QuickNote must save a note into the tier");
    let content = std::fs::read_to_string(saved).expect("saved QuickNote must be readable");
    assert!(content.contains("image attached from QuickNote"));
    assert!(content.contains("![](assets/notes-drop-"), "{content}");
    assert!(
        std::fs::read_dir(tier.join("assets"))
            .expect("QuickNote must create the tier's assets dir")
            .next()
            .is_some(),
        "staged image must persist in the tier's own assets/"
    );
}

/// A failed inbox write after attachment persistence must not strand an asset
/// that no saved note can reference.
#[test]
fn quick_note_attachment_rolls_back_new_asset_when_inbox_write_fails() {
    let mut h = HostHarness::new();
    h.app.open_quick_note_modal();
    let source =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/notes-drop.png");
    h.app
        .stage_quick_note_image(source)
        .expect("fixture must be a valid image");

    // Put a *file* where the tier directory must go, so `create_dir_all` fails
    // after the attachment has already been persisted.
    let tier = crate::notes::context_notes_dir(&h.app.router.active().root);
    std::fs::create_dir_all(tier.parent().expect("tier parent"))
        .expect("create the .plexi directory");
    std::fs::write(&tier, "block tier directory creation")
        .expect("make the later note write fail after asset persistence");

    assert!(
        !h.app.commit_quick_note("this note cannot be written"),
        "a file where the notes tier belongs must prevent creating the note"
    );

    let assets_dir = tier.join("assets");
    assert!(
        !assets_dir.exists()
            || std::fs::read_dir(&assets_dir)
                .expect("assets directory must remain readable")
                .next()
                .is_none(),
        "failed QuickNote save must roll back newly persisted assets"
    );
}

// -- QuickNote destination (stint 2265) ------------------------------------

/// Every note body saved in `tier`; empty when the tier does not exist.
fn saved_notes(tier: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(tier)
        .into_iter()
        .flatten()
        .map(|entry| entry.expect("tier entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .map(|path| std::fs::read_to_string(path).expect("saved note is readable"))
        .collect()
}

/// The global notes tier, proven to be inside this harness's own profile
/// before any test writes a note there.
fn isolated_global_tier(h: &HostHarness) -> std::path::PathBuf {
    let tier = crate::notes::global_notes_dir();
    assert!(
        tier.starts_with(h.profile_dir()),
        "the global notes tier must be the harness's, got {}",
        tier.display()
    );
    tier
}

/// Add a context rooted at `root` and leave the active context active.
/// Returns its router index.
fn add_background_context(h: &mut HostHarness, name: &str, root: &std::path::Path) -> usize {
    let active = h.app.router.active().context_id;
    let id = h.app.create_context_without_pty(name, None);
    h.app.switch_to_context_restoring_last_pane(active);
    let index = h
        .app
        .router
        .position(|context| context.context_id == id)
        .expect("the new context is in the router");
    h.app.router.get_mut(index).root = root.to_path_buf();
    assert_eq!(h.app.router.active().context_id, active);
    index
}

fn type_text(h: &mut HostHarness, text: &str) {
    h.frame(egui::RawInput {
        events: vec![egui::Event::Text(text.into())],
        ..Default::default()
    });
}

/// Press and release `key`. A press egui saw no release for reads as held,
/// and a held Tab does not cycle.
fn tap(h: &mut HostHarness, key: egui::Key) {
    h.frame(egui::RawInput {
        events: crate::testing::physical_key_taps(&[key]).collect(),
        ..Default::default()
    });
}

/// Stint 2265: Tab retargets the note to Global after typing. The text and a
/// staged image both land in the global tier and nothing in the context's.
#[test]
fn quick_note_tab_to_global_files_the_note_in_the_global_tier() {
    let mut h = HostHarness::new();
    let global = isolated_global_tier(&h);
    let current = crate::notes::context_notes_dir(&h.app.router.active().root);
    let trace = crate::testing::test_log::capture();
    h.app.open_quick_note_modal();
    h.run_frames(2);
    type_text(&mut h, "buy ");
    h.app
        .stage_quick_note_image(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/notes-drop.png"),
        )
        .expect("fixture is a valid image");

    tap(&mut h, egui::Key::Tab);
    type_text(&mut h, "oat milk");
    assert_eq!(
        h.app.quick_note_text, "buy oat milk",
        "typing goes on after Tab"
    );
    tap(&mut h, egui::Key::Enter);

    let notes = saved_notes(&global);
    assert_eq!(notes.len(), 1, "one note in the global tier: {notes:?}");
    assert!(notes[0].contains("\nbuy oat milk\n"), "{}", notes[0]);
    assert!(notes[0].contains("![](assets/notes-drop-"), "{}", notes[0]);
    assert_eq!(std::fs::read_dir(global.join("assets")).unwrap().count(), 1);
    assert!(!current.exists(), "nothing lands in the current context");
    assert!(!h
        .app
        .focus_stack
        .contains(&crate::app::FocusKind::QuickNote));

    let lines: Vec<_> = trace
        .records()
        .into_iter()
        .filter(|(_, line)| line.starts_with("QuickNote: "))
        .collect();
    assert!(
        lines
            .iter()
            .any(|(level, line)| *level == log::Level::Info && line.contains("destination=global")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|(_, line)| line.contains("oat milk")),
        "the log never holds the note text: {lines:?}"
    );
}

/// Stint 2265: Tab goes on past Global to the other contexts and wraps, and
/// Shift+Tab goes back. The note lands in the chosen context's own tier.
#[test]
fn quick_note_tab_to_another_context_files_the_note_in_its_tier() {
    let other_root = tempfile::tempdir().expect("other context root");
    let mut h = HostHarness::new();
    let global = isolated_global_tier(&h);
    let current = crate::notes::context_notes_dir(&h.app.router.active().root);
    add_background_context(&mut h, "other", other_root.path());
    h.app.open_quick_note_modal();
    h.run_frames(2);
    type_text(&mut h, "for the other project");

    // Current, Global, other, current again; then one step back to other.
    for _ in 0..3 {
        tap(&mut h, egui::Key::Tab);
    }
    h.press_key(egui::Key::Tab, egui::Modifiers::SHIFT);
    tap(&mut h, egui::Key::Enter);

    let notes = saved_notes(&crate::notes::context_notes_dir(other_root.path()));
    assert_eq!(notes.len(), 1, "one note in the other context: {notes:?}");
    assert!(
        notes[0].contains("\nfor the other project\n"),
        "{}",
        notes[0]
    );
    assert!(!global.exists() && !current.exists());
}

/// Stint 2265: with no Tab the note goes where it always did, and a
/// destination picked for one note is not kept for the next.
#[test]
fn quick_note_without_tab_files_the_note_in_the_current_context() {
    let mut h = HostHarness::new();
    let global = isolated_global_tier(&h);
    let current = crate::notes::context_notes_dir(&h.app.router.active().root);
    h.app.open_quick_note_modal();
    h.run_frames(2);
    tap(&mut h, egui::Key::Tab);
    tap(&mut h, egui::Key::Escape);

    h.app.open_quick_note_modal();
    h.run_frames(2);
    type_text(&mut h, "stays here");
    tap(&mut h, egui::Key::Enter);

    let notes = saved_notes(&current);
    assert_eq!(notes.len(), 1, "one note in the current context: {notes:?}");
    assert!(notes[0].contains("\nstays here\n"), "{}", notes[0]);
    assert!(!global.exists());
}

/// Stint 2265: only places a note can be written are offered, each folder
/// once: no parked context, no missing root, no second name for one folder.
#[test]
fn quick_note_offers_each_writable_folder_once() {
    let listed_root = tempfile::tempdir().expect("listed context root");
    let parked_root = tempfile::tempdir().expect("parked context root");
    let mut h = HostHarness::new();
    let global = isolated_global_tier(&h);
    let current_root = h.app.router.active().root.clone();
    add_background_context(&mut h, "listed", listed_root.path());
    add_background_context(&mut h, "twin", listed_root.path());
    add_background_context(&mut h, "shares current root", &current_root);
    add_background_context(&mut h, "gone", &listed_root.path().join("missing"));
    let parked = add_background_context(&mut h, "parked", parked_root.path());
    h.app.router.get_mut(parked).parked = true;
    let offered = |h: &mut HostHarness| {
        h.app.open_quick_note_modal();
        h.app
            .quick_note_destinations
            .iter()
            .map(|destination| (destination.tier.log_name(), destination.name.clone()))
            .collect::<Vec<_>>()
    };
    let current_name = h.app.router.active().name.to_string();
    let named = |tier, name: &str| (tier, name.to_string());
    assert_eq!(
        offered(&mut h),
        [
            named("current", &current_name),
            named("global", "Global"),
            named("other context", "listed"),
        ]
    );

    // A context rooted at home keeps its notes in the global tier.
    let home = tempfile::tempdir().expect("stand-in home");
    let _shared = crate::config::set_test_shared_dir(home.path().join(".plexi"));
    let active = h.app.router.active_idx();
    h.app.router.get_mut(active).root = home.path().to_path_buf();
    assert_ne!(global, crate::notes::global_notes_dir());
    assert_eq!(offered(&mut h)[0], named("global", "Global"));
    assert!(!offered(&mut h).iter().any(|(tier, _)| *tier == "current"));
}

/// Stint 2265: a save that fails at the chosen destination keeps the modal,
/// the typed text and the destination, and writes nowhere else.
#[test]
fn quick_note_failed_save_keeps_the_text_and_the_destination() {
    let mut h = HostHarness::new();
    let global = isolated_global_tier(&h);
    let current = crate::notes::context_notes_dir(&h.app.router.active().root);
    std::fs::write(&global, "a file where the tier belongs").expect("block the global tier");
    h.app.open_quick_note_modal();
    h.run_frames(2);
    type_text(&mut h, "keep me");
    tap(&mut h, egui::Key::Tab);
    tap(&mut h, egui::Key::Enter);

    assert_eq!(h.app.quick_note_text, "keep me");
    assert!(h
        .app
        .focus_stack
        .contains(&crate::app::FocusKind::QuickNote));
    assert!(
        !current.exists(),
        "a failed save never falls back elsewhere"
    );

    std::fs::remove_file(&global).expect("unblock the global tier");
    tap(&mut h, egui::Key::Enter);
    assert_eq!(saved_notes(&global).len(), 1, "Enter again saves to Global");
}

// -- Layer 2 post-CentralPanel focus guard (#1601) -------------------------

/// Helper: simulate a CentralPanel pane widget stealing egui focus between two frames.
/// Returns the egui Id of the "stealing" widget so callers can assert against it.
/// Raw focus calls are banned in production (stint 0429); this helper exists
/// precisely to simulate a rogue steal the reconciler must undo.
#[allow(clippy::disallowed_methods)]
fn steal_focus(h: &HostHarness) -> egui::Id {
    let steal_id = egui::Id::new("fake_pane_text_input_steal");
    h.ctx.memory_mut(|m| m.request_focus(steal_id));
    steal_id
}

/// Regression guard for #2124: migrated host TextField overlays must register
/// their focus intent with the UI-kit registry, and the post-CentralPanel drain
/// must re-claim focus after a pane TextInput steals it.
#[test]
fn command_palette_text_field_registry_wins_after_central_panel_steal() {
    let mut h = HostHarness::new();
    h.app.open_command_palette("");

    h.run_frames(1);
    steal_focus(&h);
    h.run_frames(1);

    assert_eq!(
        h.ctx.memory(|m| m.focused()),
        Some(egui::Id::new("palette_search")),
        "palette_search must win focus back through the host TextField registry"
    );
}

/// Regression guard for #1601: rename-pane TextEdit must retain egui focus
/// after CentralPanel renders. The between-frame steal simulates a pane TextInput
/// calling request_focus during CentralPanel — the post-CentralPanel block must
/// re-claim focus for `rename_pane_input` before the frame ends.
#[test]
fn rename_pane_overlay_focus_wins_after_central_panel_steal() {
    use crate::app::FocusKind;
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.app.renaming_pane = Some(pane);
    h.app.rename_buffer = "test name".to_string();
    h.app.push_focus_layer(FocusKind::RenamePane);
    // Frame 1: one-shot fires, focus = rename_pane_input.
    h.run_frames(1);
    // Simulate CentralPanel pane widget stealing focus.
    steal_focus(&h);
    // Frame 2: post-CentralPanel block must reclaim rename_pane_input.
    h.run_frames(1);
    assert_eq!(
        h.ctx.memory(|m| m.focused()),
        Some(egui::Id::new("rename_pane_input")),
        "rename_pane_input must win focus back after a CentralPanel pane widget steals it"
    );
}

/// Regression guard for #1601: context-rename TextEdit (modal path, sidebar hidden)
/// must retain egui focus after CentralPanel renders.
#[test]
fn context_rename_overlay_focus_wins_after_central_panel_steal() {
    use crate::app::FocusKind;
    let mut h = HostHarness::new();
    h.app.open_context_rename(0);
    h.app.context_rename.as_mut().unwrap().buffer = "new context".to_string();
    h.app.sidebar_visible = false;
    h.app.push_focus_layer(FocusKind::ContextRename);
    h.run_frames(1);
    steal_focus(&h);
    h.run_frames(1);
    assert_eq!(
        h.ctx.memory(|m| m.focused()),
        Some(egui::Id::new("rename_context_input")),
        "rename_context_input must win focus back after a CentralPanel pane widget steals it"
    );
}

/// Regression guard for #1601: edit-description TextEdit must retain egui focus
/// after CentralPanel renders.
#[test]
fn edit_description_overlay_focus_wins_after_central_panel_steal() {
    use crate::app::FocusKind;
    let mut h = HostHarness::new();
    h.app.editing_description = Some(0);
    h.app.description_buffer = "my description".to_string();
    h.app.push_focus_layer(FocusKind::ContextDescription);
    h.run_frames(1);
    steal_focus(&h);
    h.run_frames(1);
    assert_eq!(
        h.ctx.memory(|m| m.focused()),
        Some(egui::Id::new("edit_description_input")),
        "edit_description_input must win focus back after a CentralPanel pane widget steals it"
    );
}

/// Regression guard for #1601: generic text-input overlay field must retain
/// egui focus after CentralPanel renders.
#[test]
fn text_input_overlay_focus_wins_after_central_panel_steal() {
    use crate::app::{FocusKind, OverlayTarget, TextInputOverlay};
    let mut h = HostHarness::new();
    h.app.text_overlay = Some((
        TextInputOverlay {
            label: "Root directory".to_string(),
            hint: "/path/to/project".to_string(),
            buffer: String::new(),
            session: crate::ui::text_field::OpenSession::new(),
        },
        OverlayTarget::ContextRoot(h.app.router.active().context_id),
    ));
    h.app.push_focus_layer(FocusKind::TextInput);
    h.run_frames(1);
    steal_focus(&h);
    h.run_frames(1);
    assert_eq!(
        h.ctx.memory(|m| m.focused()),
        Some(egui::Id::new("text_input_overlay_field")),
        "text_input_overlay_field must win focus back after a CentralPanel pane widget steals it"
    );
}

// -- Rename pre-selection (stint 0545) ------------------------------------

/// The sorted char range of a TextEdit's current selection, if any.
fn text_selection(ctx: &egui::Context, id: egui::Id) -> Option<(usize, usize)> {
    egui::TextEdit::load_state(ctx, id)
        .and_then(|state| state.cursor.char_range())
        .map(|range| {
            let [start, end] = range.sorted_cursors();
            (start.index, end.index)
        })
}

/// Stint 0545: the rename-pane overlay (Cmd+R) must open with its prefill
/// fully selected so typing replaces the old name. The reconciler grants
/// focus post-frame, after every widget has drawn, so egui's
/// `Response::gained_focus` never fires for reconciler-granted focus —
/// `TextField` must detect the focus edge itself.
#[test]
fn rename_pane_overlay_preselects_prefill() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.app.renaming_pane = Some(pane);
    h.app.rename_buffer = "test name".to_string();
    h.app.push_focus_layer(crate::app::FocusKind::RenamePane);
    h.run_frames(3);

    let field = egui::Id::new("rename_pane_input");
    assert_eq!(
        h.ctx.memory(|m| m.focused()),
        Some(field),
        "rename field must hold focus after the reconciler grants it"
    );
    assert_eq!(
        text_selection(&h.ctx, field),
        Some((0, "test name".chars().count())),
        "rename-pane prefill must be fully selected on open"
    );
}

/// Stint 0545: the rename-context overlay (Cmd+Shift+R, sidebar hidden)
/// must open with its prefill fully selected.
#[test]
fn rename_context_overlay_preselects_prefill() {
    let mut h = HostHarness::new();
    h.app.open_context_rename(0);
    h.app.context_rename.as_mut().unwrap().buffer = "new context".to_string();
    h.app.sidebar_visible = false;
    h.app.push_focus_layer(crate::app::FocusKind::ContextRename);
    h.run_frames(3);

    let field = egui::Id::new("rename_context_input");
    assert_eq!(
        h.ctx.memory(|m| m.focused()),
        Some(field),
        "context rename field must hold focus after the reconciler grants it"
    );
    assert_eq!(
        text_selection(&h.ctx, field),
        Some((0, "new context".chars().count())),
        "rename-context prefill must be fully selected on open"
    );
}

/// Stint 0545: the File Browser rename modal (F2 on a selected entry)
/// must open with the entry name fully selected. Driven through the real
/// KeyPane path so the modal opens exactly as a keystroke opens it, on
/// OS-blurred frames so the test models the CLI-driven session where the
/// first fix silently never fired.
#[test]
fn file_browser_rename_modal_preselects_entry_name() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("alpha.txt"), b"x").expect("seed file");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(crate::file_browser::FileBrowserView::new(
            tmp.path().to_path_buf(),
        )),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.run_frames(2);

    let response_file = crate::testing::reply::expect("rename-key");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "f2".to_string(),
        response_file: Some(response_file.clone()),
    });
    run_blurred_frames(&mut h, 3);
    assert_eq!(crate::testing::reply::json(&response_file)["ok"], true);

    let field = egui::Id::new(("file_browser_rename_input", pane_id));
    assert_eq!(
        h.ctx.memory(|m| m.focused()),
        Some(field),
        "file browser rename field must hold focus while its modal is open"
    );
    assert_eq!(
        text_selection(&h.ctx, field),
        Some((0, "alpha.txt".chars().count())),
        "file browser rename prefill must be fully selected on open"
    );

    // Complete the tester's repro end-to-end: typed text must REPLACE the
    // selected prefill, and the rename must land in the source's own
    // directory (not the browse/host cwd).
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::SendToPane {
            generated_operation_id: false,
            paste: false,
            pane_id,
            text: "QQ".to_string(),
            submit: false,
            response_file: None,
            operation_id: None,
        },
    );
    run_blurred_frames(&mut h, 2);
    let enter_response = crate::testing::reply::expect("rename-enter");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "enter".to_string(),
        response_file: Some(enter_response.clone()),
    });
    run_blurred_frames(&mut h, 3);
    assert_eq!(crate::testing::reply::json(&enter_response)["ok"], true);
    assert!(
        tmp.path().join("QQ").exists(),
        "typing over the selected prefill then Enter must rename alpha.txt to QQ in place"
    );
    assert!(
        !tmp.path().join("alpha.txt").exists(),
        "the original file name must be gone after the rename"
    );
    assert!(
        !tmp.path().join("alpha.txtQQ").exists(),
        "typed text must replace the selection, never append to the prefill"
    );
}

/// Stint 0537 (review finding): queued IPC text for a just-focused pane must
/// not be swallowed by a raw-focus widget belonging to the previously focused
/// pane. The unknown-focused-id delivery path only counts for the pane that
/// already owned input on the last reconciled frame.
#[test]
fn send_to_pane_never_routes_text_into_previous_panes_raw_focus_widget() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(TextInputProbe {
            id_salt: 1,
            ..Default::default()
        }),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_a = h.state().open_panes[0];
    // Pane A renders, grabs raw egui focus, and owns input for real frames.
    h.run_frames(2);

    h.app.open_builtin_view_pane(
        Box::new(TextInputProbe {
            id_salt: 2,
            ..Default::default()
        }),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_b = *h
        .state()
        .open_panes
        .iter()
        .find(|id| **id != pane_a)
        .expect("second probe pane");

    // Queue text for B while A's raw widget still holds egui focus.
    let response_file = crate::testing::reply::expect("send-text-b");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::SendToPane {
            generated_operation_id: false,
            paste: false,
            pane_id: pane_b,
            text: "for-b-only".to_string(),
            submit: false,
            response_file: Some(response_file.clone()),
            operation_id: None,
        },
    );
    h.run_frames(4);

    let probe_text = |h: &HostHarness, pane_id| -> String {
        h.app.windows[0]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .and_then(|pane| pane.runtime.serialize_state())
            .expect("probe state")["text"]
            .as_str()
            .expect("text field")
            .to_string()
    };
    assert_eq!(
        probe_text(&h, pane_a),
        "",
        "pane A's raw-focus widget must never receive text queued for pane B"
    );
    assert_eq!(
        probe_text(&h, pane_b),
        "for-b-only",
        "pane B must consume its queued text once it owns input"
    );
}
