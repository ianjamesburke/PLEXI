use super::*;

/// Passing control for stint 0627: physical printable-key input reaches a
/// focused terminal while it remains in the ordinary tiled layout.
#[test]
fn fullscreen_input_conjunction_tiled_terminal_reaches_pty() {
    let mut h = HostHarness::new();
    let terminal = h.add_focused_terminal();
    assert!(
        h.app.windows[0].zoomed_pane.is_none(),
        "control must remain tiled"
    );

    h.terminal_backend(terminal).enable_input_tap();
    type_x_through_raw_input(&mut h);

    assert_eq!(
        h.terminal_backend(terminal).take_input_tap(),
        b"x",
        "tiled terminal must receive printable-key bytes"
    );
}

/// Failing repro for stint 0627: the same physical printable-key input and
/// terminal backend used by the tiled control must still reach the PTY after
/// production Cmd+Enter fullscreening.
#[test]
fn fullscreen_input_conjunction_fullscreen_terminal_reaches_pty() {
    let mut h = HostHarness::new();
    let terminal = h.add_focused_terminal();
    zoom_focused_pane_through_shortcut(&mut h, terminal);

    h.terminal_backend(terminal).enable_input_tap();
    type_x_through_raw_input(&mut h);

    assert_eq!(
        h.terminal_backend(terminal).take_input_tap(),
        b"x",
        "fullscreen terminal must receive the same printable-key bytes as tiled"
    );
}

/// Passing control for stint 0627: fullscreen itself does not suppress input;
/// a fullscreened editor receives the identical production RawInput and
/// updates its observable document semantics.
#[test]
fn fullscreen_input_conjunction_fullscreen_editor_updates_body() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let editor = open_focused_note(&mut h, tmp.path(), "");
    zoom_focused_pane_through_shortcut(&mut h, editor);

    type_x_through_raw_input(&mut h);

    assert_eq!(
        note_semantics(&h, editor)["source_text"],
        "x",
        "fullscreen editor must consume the same printable-key RawInput"
    );
}

// -- stint 0773: zoom round trip must not destroy note editor scroll/focus --

/// Toggling zoom OFF on a Notes/editor pane must restore the caret's scroll
/// position and egui keyboard focus, not jump to the top of the document.
/// Root cause: `clamp_scroll` (pre-fix) clamped `scroll_y` in points against
/// the CURRENT frame's viewport height every frame — zoom drastically changes
/// that viewport, and once the zoomed content fits the screen the stored
/// offset is clamped to 0 with no way back after zoom turns off.
#[test]
fn zoom_round_trip_restores_note_editor_scroll_and_focus() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    // Focus the sibling BEFORE opening the note: `place_view_pane` only splits
    // an existing tile when a pane is already focused — with no focused pane
    // it installs the new pane as the sole root, discarding the split.
    let sibling = h.add_test_pane();
    h.focus_pane(sibling);

    let body = (1..=30)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    // "split_below" stacks the note under the sibling, constraining its
    // viewport HEIGHT so the 30-line body overflows and needs real scroll.
    let pane = open_focused_note_with_layout(&mut h, tmp.path(), &body, "split_below");

    let lh = h.text_editor_mut(pane).test_view_line_height();
    let line_count = h.text_editor_mut(pane).test_line_count();
    h.text_editor_mut(pane).test_set_scroll_y(5.5 * lh);
    h.run_frames(2);

    let before = h.text_editor_mut(pane).test_view().clone();
    assert!(
        before.content_height(line_count) > before.viewport_height,
        "sanity: the tiled note must overflow its viewport (content={}, viewport={})",
        before.content_height(line_count),
        before.viewport_height
    );
    assert!(
        (before.scroll_y - 5.5 * lh).abs() < 0.5,
        "sanity: scroll_y must not already be clamped to 0 while tiled; scroll_y={}",
        before.scroll_y
    );
    let top_line_before = before.visible_lines(line_count).start;

    let focus_id = h.text_editor_mut(pane).test_content_focus_id();
    assert_eq!(
        note_semantics(&h, pane)["focused"],
        true,
        "editor must hold semantic focus before zoom"
    );
    assert_eq!(
        h.ctx.memory(|m| m.has_focus(focus_id)),
        true,
        "editor must hold egui focus before zoom"
    );

    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    ); // zoom on
    h.run_frames(2);
    assert!(h.app.windows[0].zoomed_pane.is_some(), "zoom must be on");

    let zoomed = h.text_editor_mut(pane).test_view().clone();
    assert!(
        zoomed.content_height(line_count) <= zoomed.viewport_height + 1.0,
        "sanity: the zoomed (fullscreen) viewport must fit the whole note, \
         exercising the clamp path (content={}, viewport={})",
        zoomed.content_height(line_count),
        zoomed.viewport_height
    );
    assert_eq!(
        note_semantics(&h, pane)["focused"],
        true,
        "editor must keep semantic focus through zoom on"
    );
    assert!(
        zoomed.visible_lines(line_count).contains(&top_line_before),
        "zoomed viewport (which fits everything) must still include the pre-zoom top line"
    );

    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    ); // zoom off
    h.run_frames(2);
    assert!(h.app.windows[0].zoomed_pane.is_none(), "zoom must be off");

    let after = h.text_editor_mut(pane).test_view().clone();
    assert!(
        (after.scroll_y - before.scroll_y).abs() < 0.01,
        "zoom off must restore the pre-zoom scroll offset; before={} after={}",
        before.scroll_y,
        after.scroll_y
    );
    assert_eq!(
        after.visible_lines(line_count).start,
        top_line_before,
        "zoom off must restore the pre-zoom top visible line"
    );
    assert_eq!(
        note_semantics(&h, pane)["focused"],
        true,
        "editor must keep semantic focus after zoom off"
    );
    assert_eq!(
        h.ctx.memory(|m| m.has_focus(focus_id)),
        true,
        "editor must keep egui focus after zoom off"
    );
}

#[test]
fn scroll_regression_open_wrapped_note_reveals_end_caret() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let body = "A long paragraph which continues onto many display rows. ".repeat(150);
    let notes_dir = crate::notes::context_notes_dir(tmp.path());
    std::fs::create_dir_all(&notes_dir).expect("create note tier");
    let path = notes_dir.join("long-note.md");
    std::fs::write(&path, &body).expect("seed note");
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new(path)),
        crate::app::permissions::PluginPermissions::builtin(),
        notes_dir,
        None,
        Some("split_h"),
        None,
    );
    let pane = *h.app.windows[0].panes.keys().next().expect("note pane");
    h.focus_pane(pane);
    h.run_frames(3);
    let sem = note_semantics(&h, pane);
    let view = h.text_editor_mut(pane).test_view();
    let caret = crate::editor::cursor::Cursor::new(0, body.chars().count());
    assert_eq!(sem["caret"].as_u64(), Some(body.chars().count() as u64));
    assert!(
        view.cursor_visible(caret, 1),
        "opened note caret must be visible after wrapping"
    );
}

/// A wrapped note's rewrap on zoom (viewport width changes with a side-by-side
/// sibling) must not shift which source line sits at the top of the viewport.
/// Root cause: the same points-based `scroll_y` that a viewport-height clamp
/// destroys can also land on a different source line after a rewrap changes
/// row breaks, even when the height clamp itself does not fire.
#[test]
fn zoom_preserves_wrapped_note_top_line_across_rewrap() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let sibling = h.add_test_pane();
    h.focus_pane(sibling);

    // 60 long paragraphs: at a narrower (tiled) width they wrap into more
    // display rows than at a wider (zoomed) width, so zoom actually rewraps.
    let body = (0..60)
        .map(|n| format!("paragraph {n} {}", "word ".repeat(60)))
        .collect::<Vec<_>>()
        .join("\n\n");
    // "split_h" places the note beside the sibling, constraining its viewport
    // WIDTH so zoom (full window width) triggers a rewrap.
    let pane = open_focused_note_with_layout(&mut h, tmp.path(), &body, "split_h");

    let line_count = h.text_editor_mut(pane).test_line_count();
    let target_line = 20;
    let target_top = h.text_editor_mut(pane).test_view().line_top(target_line);
    h.text_editor_mut(pane).test_set_scroll_y(target_top);
    h.run_frames(2);

    let before = h.text_editor_mut(pane).test_view().clone();
    assert!(
        before.content_height(line_count) > before.viewport_height,
        "sanity: the wrapped note must overflow its side-by-side viewport"
    );
    let rows_before = before.layout.display_row_count();
    let top_line_before = before.visible_lines(line_count).start;

    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    ); // zoom on
    h.run_frames(2);

    let zoomed = h.text_editor_mut(pane).test_view().clone();
    assert_ne!(
        zoomed.layout.display_row_count(),
        rows_before,
        "sanity: the wider zoomed viewport must actually rewrap the note"
    );
    assert_eq!(
        zoomed.visible_lines(line_count).start,
        top_line_before,
        "zoom on must keep the same top source line despite the rewrap"
    );

    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    ); // zoom off
    h.run_frames(2);

    let after = h.text_editor_mut(pane).test_view().clone();
    assert!(
        (after.scroll_y - before.scroll_y).abs() < 0.01,
        "zoom off must restore the pre-zoom scroll offset; before={} after={}",
        before.scroll_y,
        after.scroll_y
    );
    assert_eq!(
        after.visible_lines(line_count).start,
        top_line_before,
        "zoom off must restore the pre-zoom top source line"
    );
}

/// A fresh scratch editor opened while the host is occluded still owns input
/// once it becomes visible: pane text waits for the editor's first focusable
/// render instead of being discarded by that render's preamble.
#[test]
fn blank_text_editor_open_acquires_input_focus() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let open_response = crate::testing::reply::expect("blank-editor-open");
    h.inject_ipc(HostRequest::SpawnPane {
        type_id: "text-editor".to_string(),
        layout: Some("split_h".to_string()),
        args: vec![],
        from_pane_id: None,
        request_id: None,
        response_file: Some(open_response.clone()),
        ephemeral: false,
        cwd: Some(tmp.path().to_string_lossy().into_owned()),
        no_focus: false,
        path: None,
        workspace_root: None,
        target_context: None,
        context_name: None,
        name: None,
        agent: None,
        boot_timeout_secs: None,
        worktree: None,
        result_schema: None,
    });
    // R3 moved IPC draining into logic so the editor can be opened while eframe
    // skips ui for an occluded window. At this point no text surface has
    // rendered or received egui focus yet.
    h.hidden_frame();
    let pane_id = crate::testing::reply::json(&open_response)["pane_id"]
        .as_u64()
        .expect("open response pane id");

    let text_response = crate::testing::reply::expect("blank-editor-text");
    h.inject_ipc(HostRequest::SendToPane {
        generated_operation_id: false,
        paste: false,
        pane_id,
        text: "hello".to_string(),
        submit: false,
        response_file: Some(text_response.clone()),
        operation_id: None,
    });
    h.hidden_frame();
    h.run_frames(4);
    assert_eq!(crate::testing::reply::json(&text_response)["ok"], true);
    let after_text = note_semantics(&h, pane_id);
    assert_eq!(after_text["source_text"], "hello");
    assert_eq!(
        after_text["focused"], true,
        "editor owns input after first visible render"
    );

    let key_response = crate::testing::reply::expect("blank-editor-ctrl-enter");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "ctrl+enter".to_string(),
        response_file: Some(key_response.clone()),
    });
    h.run_frames(1);
    assert_ne!(
        crate::testing::reply::json(&key_response)["disposition"],
        "passthrough",
        "focused editor must own Ctrl+Enter rather than fall through to pane routing"
    );
}

/// Ctrl+Enter with the caret inside a Markdown link activates it through the
/// real key path — the target note opens in a split (stint 0506 item 3).
#[test]
fn ctrl_enter_activates_markdown_link_at_caret() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("target.md"), "target body").expect("seed target");
    let mut h = HostHarness::new();
    // Caret defaults to (0,0), inside the leading [md](target.md) link.
    let pane_id = open_focused_note(&mut h, tmp.path(), "[md](target.md) rest");

    h.press_key(egui::Key::Enter, egui::Modifiers::CTRL);
    h.run_frames(1);

    let state = note_semantics(&h, pane_id);
    assert_eq!(
        state["last_link_activation"]["outcome"], "opened_note",
        "Ctrl+Enter should activate the markdown link at caret; state={state}"
    );
    assert_eq!(h.pane_count(), 2, "the target note opens in a split");
    // Text being edited keeps Ctrl+Enter: no actions menu (stint 1940).
    assert!(
        h.app.actions_menu.is_none(),
        "the editor opens no actions menu"
    );
}

/// Ctrl+Enter on a `[[wiki]]` link to a nonexistent note creates the note and
/// opens it (stint 0506 items 3 + 4).
#[test]
fn ctrl_enter_on_missing_wiki_link_creates_and_opens_note() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    // The source note lives outside any tier, so an unresolved `[[link]]` is
    // created in the global tier — the harness isolates it to a tempdir.
    let notes_dir = crate::notes::global_notes_dir();
    std::fs::create_dir_all(&notes_dir).expect("notes dir");
    let pane_id = open_focused_note(&mut h, tmp.path(), "[[fresh-idea]] rest");

    h.press_key(egui::Key::Enter, egui::Modifiers::CTRL);
    h.run_frames(1);

    let state = note_semantics(&h, pane_id);
    assert_eq!(
        state["last_link_activation"]["outcome"], "created_note",
        "missing wiki target should be created; state={state}"
    );
    assert!(notes_dir.join("fresh-idea.md").exists());
    assert_eq!(h.pane_count(), 2, "the new note opens in a split");
}

/// Escape while the note body is focused releases the editor to pane-level
/// navigation: the pane stays open and focused, but the editor no longer owns
/// the keyboard (stint 0506 item 1 / stint 0496).
#[test]
fn escape_releases_note_editor_to_pane_navigation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let pane_id = open_focused_note(&mut h, tmp.path(), "hello world");

    let before = note_semantics(&h, pane_id);
    assert_eq!(before["focused"], true, "editor owns input before Escape");
    let panes_before = h.pane_count();

    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.run_frames(2);

    let after = note_semantics(&h, pane_id);
    assert_eq!(after["input_released"], true, "Escape releases the editor");
    assert_eq!(after["focused"], false, "editor no longer holds egui focus");
    assert_eq!(h.pane_count(), panes_before, "the pane stays open");
    use crate::app::input_owner::InputOwner;
    let ctx = h.ctx.clone();
    assert_eq!(
        h.app.input_owner(&ctx),
        InputOwner::Pane(pane_id),
        "the pane stays focused for pane-level navigation"
    );
}

// -- stint 2084: keys typed in the frame an editor gains focus ---------------

fn editor_text(h: &mut HostHarness, pane_id: PaneId) -> String {
    h.text_editor_mut(pane_id).open_buffer().text
}

/// Cmd+Shift+Space and the first typed characters arrive in one delivery:
/// the new scratchpad keeps every character.
#[test]
fn scratchpad_keeps_text_typed_in_the_frame_it_opens() {
    let mut h = HostHarness::new();
    h.run_frames(2);
    let before: std::collections::HashSet<PaneId> =
        h.app.windows[0].panes.keys().copied().collect();
    let chord = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
    frame_with_events(
        &mut h,
        vec![
            egui::Event::Key {
                key: egui::Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: chord,
            },
            egui::Event::Text("abc".into()),
        ],
    );
    let pane_id = *h.app.windows[0]
        .panes
        .keys()
        .find(|id| !before.contains(id))
        .expect("Cmd+Shift+Space opens a scratchpad pane");
    h.run_frames(2);
    h.render_png(crate::ui_tests::evidence_png!())
        .expect("render the scratchpad");
    assert!(
        editor_text(&mut h, pane_id).ends_with("abc"),
        "text typed in the opening frame must land in the scratchpad: {:?}",
        editor_text(&mut h, pane_id)
    );
}

// -- stint 2093: the scratchpad opens beside the work, not over it -----------

/// Press Cmd+Shift+Space and type `text` in the same frame; returns the pane
/// the press added, or `None` when it added none (an overlay reuses its id).
fn press_scratchpad_and_type(h: &mut HostHarness, text: &str) -> Option<PaneId> {
    let before: std::collections::HashSet<PaneId> =
        h.app.windows[0].panes.keys().copied().collect();
    frame_with_events(
        h,
        vec![
            egui::Event::Key {
                key: egui::Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            },
            egui::Event::Text(text.into()),
        ],
    );
    h.run_frames(2);
    h.app.windows[0]
        .panes
        .keys()
        .copied()
        .find(|id| !before.contains(id))
}

fn painted_pane_rect(h: &HostHarness, pane_id: PaneId) -> egui::Rect {
    let tree = &h.app.windows[0].tree;
    let tile = tree.tiles.find_pane(&pane_id).expect("pane tile");
    tree.tiles.rect(tile).expect("painted pane rect")
}

fn set_view_placement(h: &mut HostHarness, view: &str, placement: &str) {
    h.app.config.views = Some(std::collections::HashMap::from([(
        view.to_string(),
        crate::config::ViewConfig {
            placement: Some(placement.to_string()),
        },
    )]));
}

/// Cmd+Shift+Space opens the scratchpad as a split right of the focused
/// pane, keeps keys typed in the same frame, and closing it hands focus back
/// to the pane it came from.
#[test]
fn scratchpad_splits_right_of_focused_pane_and_closes_back_to_it() {
    let mut h = HostHarness::new();
    let origin = h.add_test_pane();
    h.focus_pane(origin);
    h.run_frames(2);

    let scratch = press_scratchpad_and_type(&mut h, "abc")
        .expect("the scratchpad opens as a new pane, not over the focused one");
    let origin_rect = painted_pane_rect(&h, origin);
    let scratch_rect = painted_pane_rect(&h, scratch);
    assert!(
        scratch_rect.left() >= origin_rect.right(),
        "scratchpad {scratch_rect:?} must sit right of its origin {origin_rect:?}"
    );
    assert!(
        editor_text(&mut h, scratch).ends_with("abc"),
        "text typed with the chord lands in the split: {:?}",
        editor_text(&mut h, scratch)
    );
    assert_eq!(h.app.active_focused_pane_id(), Some(scratch));

    h.app.close_focused();
    h.run_frames(2);
    assert!(!h.app.windows[0].panes.contains_key(&scratch));
    assert_eq!(
        h.app.active_focused_pane_id(),
        Some(origin),
        "closing the scratchpad returns focus to its origin pane"
    );
}

/// `[views.text-editor] placement` overrides the scratchpad default.
#[test]
fn scratchpad_placement_setting_overrides_split_back_to_overlay() {
    let mut h = HostHarness::new();
    let origin = h.add_test_pane();
    h.focus_pane(origin);
    h.run_frames(2);
    set_view_placement(&mut h, "text-editor", "overlay");

    assert_eq!(press_scratchpad_and_type(&mut h, "abc"), None);
    assert_eq!(h.app.windows[0].panes.len(), 1, "the scratchpad overlays");
    assert!(
        editor_text(&mut h, origin).ends_with("abc"),
        "the overlay editor took the pane id and the typed keys"
    );
}

/// Note open keeps its overlay default and reads the same setting.
#[test]
fn note_open_overlays_by_default_and_splits_under_the_setting() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let note = tmp.path().join("note.md");
    std::fs::write(&note, "hello").expect("seed note");
    for (setting, panes) in [(None, 1), (Some("split_h"), 2)] {
        let mut h = HostHarness::new();
        let origin = h.add_test_pane();
        h.focus_pane(origin);
        h.run_frames(2);
        if let Some(placement) = setting {
            set_view_placement(&mut h, "text-editor", placement);
        }
        h.app
            .open_text_editor_at_path(note.clone())
            .expect("note opens");
        h.run_frames(2);
        assert_eq!(
            h.app.windows[0].panes.len(),
            panes,
            "placement setting {setting:?}"
        );
    }
}

/// Host focus moves to an editor pane and keys arrive in that same frame.
#[test]
fn editor_keeps_text_typed_in_the_frame_it_gains_pane_focus() {
    let first_dir = tempfile::tempdir().expect("tempdir");
    let second_dir = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let target = open_focused_note(&mut h, first_dir.path(), "");
    let other = open_focused_note(&mut h, second_dir.path(), "");
    assert_eq!(note_semantics(&h, other)["focused"], true);

    h.focus_pane(target);
    frame_with_events(&mut h, vec![egui::Event::Text("abc".into())]);
    h.run_frames(1);
    assert_eq!(
        editor_text(&mut h, target),
        "abc",
        "the newly focused editor keeps the keys"
    );
    assert_eq!(
        editor_text(&mut h, other),
        "",
        "the old owner receives nothing"
    );
}

/// After Escape, `i` re-enters edit mode; text typed after it in the same
/// frame is kept and only the `i` is consumed.
#[test]
fn reentry_key_is_consumed_but_following_text_is_kept() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let pane_id = open_focused_note(&mut h, tmp.path(), "");
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.run_frames(2);
    assert_eq!(note_semantics(&h, pane_id)["input_released"], true);

    frame_with_events(
        &mut h,
        vec![
            egui::Event::Key {
                key: egui::Key::I,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("i".into()),
            egui::Event::Text("abc".into()),
        ],
    );
    h.run_frames(1);
    assert_eq!(note_semantics(&h, pane_id)["input_released"], false);
    assert_eq!(editor_text(&mut h, pane_id), "abc");
}

/// Text typed into an overlay in the delivery that closes it belonged to the
/// overlay; the editor behind, which takes focus at once, never receives it.
#[test]
fn text_in_the_frame_an_overlay_closes_does_not_reach_the_editor_behind() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let note = open_focused_note(&mut h, tmp.path(), "");
    h.app.open_quick_note_modal();
    h.run_frames(2);

    frame_with_events(
        &mut h,
        vec![
            egui::Event::Text("q".into()),
            pressed_key(egui::Key::Escape),
        ],
    );
    h.run_frames(1);
    assert!(
        !h.app
            .focus_stack
            .contains(&crate::app::FocusKind::QuickNote),
        "Escape closes QuickNote"
    );
    assert_eq!(editor_text(&mut h, note), "");
}

/// A multiline dialog field (`TextArea`) that opens and receives keys in the
/// same frame keeps them, replacing the old text it selects on open. The
/// dialog has been shown once: egui's first-ever pass of a new `Area` is an
/// invisible sizing pass that takes no input, whoever holds focus.
#[test]
fn multiline_dialog_field_keeps_text_typed_in_the_frame_it_opens() {
    let mut h = HostHarness::new();
    h.app.open_description_edit(0);
    h.run_frames(2);
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.run_frames(2);
    assert!(
        h.app.editing_description.is_none(),
        "Escape closes the dialog"
    );
    h.app.router.get_mut(0).description = Some("old".into());
    h.app.open_description_edit(0);
    frame_with_events(&mut h, vec![egui::Event::Text("abc".into())]);
    h.run_frames(1);
    assert_eq!(h.app.description_buffer, "abc");
}

/// A plugin `TextInput` with autofocus keeps keys typed in the frame host
/// focus moves to its pane.
#[test]
fn plugin_text_input_keeps_text_typed_in_the_frame_its_pane_gains_focus() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let probe = h.launch_dev_view("search-nav-probe");
    h.focus_pane(probe);
    h.run_frames(2);
    wait_for_text_label(&mut h, probe, "query:", "query:");
    let note = open_focused_note(&mut h, dir.path(), "");
    assert_eq!(note_semantics(&h, note)["focused"], true);

    h.focus_pane(probe);
    frame_with_events(
        &mut h,
        vec![pressed_key(egui::Key::X), egui::Event::Text("x".into())],
    );
    wait_for_text_label(&mut h, probe, "query:", "query:x");
    assert_eq!(
        editor_text(&mut h, note),
        "",
        "the old owner receives nothing"
    );
}

// -- stint 2136: search fields and the Assistant input -----------------------

fn command_key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    }
}

/// Cmd+F and the first query characters arrive in one delivery: the find
/// bar keeps them and the body is untouched.
#[test]
fn find_bar_keeps_text_typed_in_the_frame_it_opens() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let note = open_focused_note(&mut h, tmp.path(), "hello");
    frame_with_events(
        &mut h,
        vec![command_key(egui::Key::F), egui::Event::Text("abc".into())],
    );
    h.run_frames(1);
    h.render_png(crate::ui_tests::evidence_png!())
        .expect("render the find bar");
    assert_eq!(
        h.text_editor_mut(note).test_find_query().as_deref(),
        Some("abc")
    );
    assert!(
        !editor_text(&mut h, note).contains("abc"),
        "the body receives nothing"
    );
}

/// Cmd+F in the file browser and the first query characters arrive in one
/// delivery: the search field keeps them.
#[test]
fn file_browser_search_keeps_text_typed_in_the_frame_it_opens() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(2);
    frame_with_events(
        &mut h,
        vec![command_key(egui::Key::F), egui::Event::Text("abc".into())],
    );
    h.run_frames(1);
    assert_eq!(note_semantics(&h, pane)["search_query"], "abc");
}

/// Cmd+0 and the first characters arrive in one delivery: a QuickNote that
/// has been shown before keeps them.
#[test]
fn quick_note_keeps_text_typed_in_the_frame_it_reopens() {
    let mut h = HostHarness::new();
    h.app.open_quick_note_modal();
    h.run_frames(2);
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.run_frames(2);
    assert!(!h
        .app
        .focus_stack
        .contains(&crate::app::FocusKind::QuickNote));
    frame_with_events(
        &mut h,
        vec![
            command_key(egui::Key::Num0),
            egui::Event::Text("abc".into()),
        ],
    );
    h.run_frames(1);
    h.render_png(crate::ui_tests::evidence_png!())
        .expect("render QuickNote");
    assert_eq!(h.app.quick_note_text, "abc");
}

/// Only input after the opening chord belongs to the new modal: text typed
/// before Cmd+0 in the same delivery never reaches QuickNote.
#[test]
fn quick_note_takes_only_text_typed_after_its_chord() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    open_focused_note(&mut h, tmp.path(), "hello");
    frame_with_events(
        &mut h,
        vec![
            egui::Event::Text("xy".into()),
            command_key(egui::Key::Num0),
            egui::Event::Text("ab".into()),
        ],
    );
    h.run_frames(1);
    assert_eq!(h.app.quick_note_text, "ab");
}

/// An Enter typed before Cmd+R in the same delivery was the pane's, not the
/// rename dialog's: the dialog stays open and nothing is committed.
#[test]
fn rename_pane_ignores_enter_typed_before_its_chord() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(2);
    frame_with_events(
        &mut h,
        vec![pressed_key(egui::Key::Enter), command_key(egui::Key::R)],
    );
    h.run_frames(1);
    assert!(h
        .app
        .focus_stack
        .contains(&crate::app::FocusKind::RenamePane));
    assert_eq!(
        h.app.renaming_pane,
        Some(pane),
        "the rename is not committed"
    );
}

/// The first-ever Cmd+0 frame is also egui's sizing pass for the new modal
/// `Area` (`request_discard` in `src/ui/overlay.rs`); the text still lands.
#[test]
fn quick_note_keeps_text_typed_in_the_frame_it_first_opens() {
    let mut h = HostHarness::new();
    h.run_frames(2);
    frame_with_events(
        &mut h,
        vec![
            command_key(egui::Key::Num0),
            egui::Event::Text("abc".into()),
        ],
    );
    h.run_frames(1);
    assert_eq!(h.app.quick_note_text, "abc");
}
