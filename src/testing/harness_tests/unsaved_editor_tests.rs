use super::*;

// ─── Editor release gate: host-driven layer (stint 0479) ─────────────────────

/// One host-level input step for the notes pane: either raw text through
/// `SendToPane` or a key combo through `KeyPane`.
enum GateHostInput {
    Text(String),
    Key(String),
}

fn gate_movement_key(movement: crate::editor::commands::Movement, extend: bool) -> Option<String> {
    use crate::editor::commands::Movement;
    let base = match movement {
        Movement::Left => "left",
        Movement::Right => "right",
        Movement::Up => "up",
        Movement::Down => "down",
        Movement::WordLeft => "alt+left",
        Movement::WordRight => "alt+right",
        Movement::LineStart => "cmd+left",
        Movement::LineEnd => "cmd+right",
        Movement::VisualLineStart => "home",
        Movement::VisualLineEnd => "end",
        Movement::DocStart => "cmd+up",
        Movement::DocEnd => "cmd+down",
        Movement::PageUp(_) | Movement::PageDown(_) => return None,
    };
    Some(if extend {
        format!("shift+{base}")
    } else {
        base.to_string()
    })
}

/// Maps a pure editor command onto the equivalent installed-host inputs, or
/// `None` when the host keyboard surface cannot express it (IME, page
/// movement, non-collapsed pointer placements). `SetCursor` expands into an
/// arrow-key walk, valid for the ASCII documents the whitelist uses.
fn gate_host_inputs_for(command: &crate::editor::EditorCommand) -> Option<Vec<GateHostInput>> {
    use crate::editor::EditorCommand;
    let key = |k: &str| Some(vec![GateHostInput::Key(k.to_string())]);
    match command {
        EditorCommand::InsertText(text) => Some(vec![GateHostInput::Text(text.clone())]),
        EditorCommand::InsertNewline | EditorCommand::MarkdownNewline => key("enter"),
        EditorCommand::Backspace | EditorCommand::MarkdownBackspace => key("backspace"),
        EditorCommand::DeleteForward => key("delete"),
        EditorCommand::MarkdownIndent => key("tab"),
        EditorCommand::MarkdownOutdent => key("shift+tab"),
        EditorCommand::Undo => key("cmd+z"),
        EditorCommand::Redo => key("cmd+shift+z"),
        EditorCommand::SelectAll => key("cmd+a"),
        EditorCommand::Move { movement, extend } => {
            gate_movement_key(*movement, *extend).map(|k| vec![GateHostInput::Key(k)])
        }
        EditorCommand::SetCursor(cursor) => {
            let mut keys = vec![GateHostInput::Key("cmd+up".to_string())];
            keys.extend((0..cursor.line).map(|_| GateHostInput::Key("down".to_string())));
            keys.push(GateHostInput::Key("cmd+left".to_string()));
            keys.extend((0..cursor.column).map(|_| GateHostInput::Key("right".to_string())));
            Some(keys)
        }
        _ => None,
    }
}

/// Gate cases the host keyboard surface can replay faithfully in a Markdown
/// note: every command maps, and the plain command matches what the widget's
/// Markdown key bindings dispatch (Enter → MarkdownNewline etc. degrade to
/// the same plain behavior on these inputs).
const GATE_HARNESS_CASES: &[&str] = &[
    "plain_typing",
    "typing_after_move_two_groups",
    "unicode_accented_typing",
    "grapheme_combining_backspace",
    "zwj_emoji_backspace",
    "flag_emoji_typing",
    "combining_mark_left_navigation",
    "nav_word_left",
    "nav_word_right",
    "nav_vertical_goal_clamp",
    "home_end_equivalents",
    "doc_start_end_movements",
    "select_all_replace",
    "shift_word_select",
    "delete_forward_at_end_noop",
    "backspace_join_lines",
    "undo_coalesced_group",
    "redo_after_undo",
    "redo_invalidated_by_new_edit",
    "markdown_newline_unordered",
    "markdown_newline_task",
    "markdown_newline_quote",
    "markdown_empty_continuation_exits",
    "markdown_backspace_empty_marker",
    "markdown_backspace_plain_content",
    "smart_backspace_indent_level",
    "newline_carries_auto_indent",
];

#[test]
fn unsaved_plain_file_close_owns_keyboard_and_discard_preserves_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("document.txt");
    std::fs::write(&path, b"original bytes\n").unwrap();
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new(
            path.clone(),
        )),
        crate::app::permissions::PluginPermissions::builtin(),
        dir.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane = *h.state().open_panes.last().unwrap();
    h.focus_pane(pane);
    h.run_frames(2);
    h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
    h.app.close_focused_view();
    h.run_frames(2);
    assert_eq!(
        h.app.focus_stack.top().as_ref().map(|kind| kind.name()),
        Some("UnsavedChanges")
    );
    h.press_key(egui::Key::D, egui::Modifiers::NONE);
    h.run_frames(2);
    assert!(!h.app.windows[0].panes.contains_key(&pane));
    assert_eq!(std::fs::read(&path).unwrap(), b"original bytes\n");
}

fn unsaved_editor_fixture() -> (tempfile::TempDir, std::path::PathBuf, HostHarness, PaneId) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("document.txt");
    std::fs::write(&path, b"original bytes\n").unwrap();
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new(
            path.clone(),
        )),
        crate::app::permissions::PluginPermissions::builtin(),
        dir.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane = *h.state().open_panes.last().unwrap();
    h.focus_pane(pane);
    h.run_frames(2);
    (dir, path, h, pane)
}

#[test]
fn unsaved_dialog_save_default_and_discard_alias() {
    for (key, modifiers, expected) in [
        (egui::Key::S, egui::Modifiers::COMMAND, "unsaved edits"),
        (egui::Key::Enter, egui::Modifiers::NONE, "unsaved edits"),
        (egui::Key::D, egui::Modifiers::COMMAND, "original bytes\n"),
    ] {
        let (_dir, path, mut h, pane) = unsaved_editor_fixture();
        let pane_count = h.state().open_panes.len();
        h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
        h.app.close_focused_view();
        h.run_frames(2);
        h.press_key(key, modifiers);
        h.run_frames(2);
        assert!(!h.app.windows[0].panes.contains_key(&pane));
        assert_eq!(
            h.state().open_panes.len(),
            pane_count - 1,
            "discard alias must not split"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert!(h.app.focus_stack.is_empty());
    }
}

#[test]
fn unsaved_dialog_cancel_and_unrecognized_input_never_edit_buffer() {
    use crate::app::input_owner::{InputOwner, OverlaySurface};
    use crate::app::FocusKind;
    let (_dir, path, mut h, pane) = unsaved_editor_fixture();
    h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
    h.app.close_focused_view();
    h.run_frames(2);
    assert_eq!(
        h.app.host_input_owner(),
        InputOwner::Overlay(OverlaySurface::Layer(FocusKind::UnsavedChanges))
    );
    h.press_key(
        egui::Key::D,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    h.run_frames(2);
    assert!(
        h.app.windows[0].panes.contains_key(&pane),
        "Cmd+Shift+D must not discard"
    );
    h.press_key(egui::Key::X, egui::Modifiers::NONE);
    h.run_frames(2);
    assert_eq!(h.text_editor_mut(pane).open_buffer().text, "unsaved edits");
    assert_eq!(
        h.app.focus_stack.top().as_ref(),
        Some(&FocusKind::UnsavedChanges)
    );
    h.frame(egui::RawInput {
        events: vec![
            egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("must not leak".into()),
        ],
        ..Default::default()
    });
    h.run_frames(2);
    assert!(h.app.focus_stack.is_empty());
    assert_eq!(h.app.host_input_owner(), InputOwner::Pane(pane));
    assert_eq!(h.text_editor_mut(pane).open_buffer().text, "unsaved edits");
    assert!(h.text_editor_mut(pane).open_buffer().dirty);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original bytes\n");
    h.text_editor_mut(pane).test_discard_unsaved();
}

#[test]
fn unsaved_dialog_cancel_preserves_caret_selection_and_scroll() {
    let (_dir, _path, mut h, pane) = unsaved_editor_fixture();
    let body: String = (0..200).map(|n| format!("line {n}\n")).collect();
    h.text_editor_mut(pane).test_set_unsaved(&body);
    h.text_editor_mut(pane).test_select((40, 2), (44, 5));
    h.text_editor_mut(pane).test_set_scroll_y(300.0);
    h.run_frames(2);
    let state = |h: &mut HostHarness| {
        let state = crate::app::view_trait::View::semantic_state(h.text_editor_mut(pane)).unwrap();
        (state["primary_selection"].clone(), state["scroll"].clone())
    };
    let before = state(&mut h);
    assert_ne!(before.0["anchor"], before.0["caret"], "selection is set");
    assert!(before.1["y"].as_f64().unwrap() > 0.0, "scroll is set");

    h.app.close_focused_view();
    h.run_frames(2);
    assert_eq!(
        h.app.focus_stack.top().as_ref().map(|kind| kind.name()),
        Some("UnsavedChanges")
    );
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.run_frames(2);
    assert!(h.app.focus_stack.is_empty());
    assert_eq!(
        state(&mut h),
        before,
        "Cancel must not move caret, selection or scroll"
    );
    h.text_editor_mut(pane).test_discard_unsaved();
}

#[test]
fn unsaved_dialog_clean_close_has_no_modal() {
    let (_dir, _path, mut h, pane) = unsaved_editor_fixture();
    h.app.close_focused_view();
    h.run_frames(2);
    assert!(!h.app.windows[0].panes.contains_key(&pane));
    assert!(h.app.focus_stack.is_empty());
}

#[test]
fn unsaved_dialog_switch_cancel_discard_and_save() {
    use crate::app::view_trait::View;
    for (key, modifiers, switches, expected) in [
        (
            egui::Key::Escape,
            egui::Modifiers::NONE,
            false,
            "original bytes\n",
        ),
        (
            egui::Key::D,
            egui::Modifiers::NONE,
            true,
            "original bytes\n",
        ),
        (
            egui::Key::S,
            egui::Modifiers::COMMAND,
            true,
            "unsaved edits",
        ),
    ] {
        let (dir, path, mut h, pane) = unsaved_editor_fixture();
        let next = dir.path().join("next.txt");
        std::fs::write(&next, "target contents").unwrap();
        h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
        h.text_editor_mut(pane)
            .restore_state(&serde_json::json!({"path": next}));
        h.run_frames(2);
        assert_eq!(
            h.app.focus_stack.top().as_ref().map(|k| k.name()),
            Some("UnsavedChanges")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original bytes\n");
        h.press_key(key, modifiers);
        h.run_frames(2);
        let buffer = h.text_editor_mut(pane).open_buffer();
        assert_eq!(
            buffer.path,
            if switches { &next } else { &path }.display().to_string()
        );
        assert_eq!(
            buffer.text,
            if switches {
                "target contents"
            } else {
                "unsaved edits"
            }
        );
        assert_eq!(buffer.dirty, !switches);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert!(h.app.focus_stack.is_empty());
        h.text_editor_mut(pane).test_discard_unsaved();
    }
}

/// Stint 1538 part 1: "Restart to update" asks about an unsaved buffer as
/// Cmd+Q does: the unsaved-changes prompt opens, no quit starts, and the
/// buffer is untouched. Evidence PNG: the prompt on this route.
#[test]
fn update_restart_asks_about_an_unsaved_buffer() {
    crate::app::quit::test_restart_scheduler::take();
    let (_dir, path, mut h, pane) = unsaved_editor_fixture();
    h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
    h.app.quit_coordinator.queue_update_restart();
    // On the old path the quit is already accepted after one frame (and a
    // further frame would run it), so check that first.
    h.run_frames(1);
    assert!(
        !h.app.quit_coordinator.is_active(),
        "update restart started the quit without asking"
    );
    h.run_frames(1);
    let asked = h.app.focus_stack.top().as_ref().map(|k| k.name()) == Some("UnsavedChanges");
    let quitting = h.app.quit_coordinator.is_active();
    h.render_png(crate::ui_tests::evidence_png!())
        .expect("render the prompt");
    assert!(
        asked && !quitting,
        "update restart did not ask: prompt shown {asked}, quit already accepted {quitting}"
    );
    assert_eq!(h.text_editor_mut(pane).open_buffer().text, "unsaved edits");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original bytes\n");
    assert_eq!(
        crate::app::quit::test_restart_scheduler::take(),
        0,
        "no restart scheduled"
    );
    h.text_editor_mut(pane).test_discard_unsaved();
}

/// Stint 1538 part 1: cancelling that prompt keeps the buffer and leaves the
/// update ready; pressing Restart again once nothing is unsaved restarts.
#[test]
fn update_restart_cancelled_then_restarted_after_discarding() {
    crate::app::quit::test_restart_scheduler::take();
    let (_dir, _path, mut h, pane) = unsaved_editor_fixture();
    h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
    h.app.quit_coordinator.queue_update_restart();
    // On the old path the quit is accepted after one frame; fail here rather
    // than let a later frame end the test process.
    h.run_frames(1);
    assert!(
        !h.app.quit_coordinator.is_active(),
        "update restart started the quit without asking"
    );
    h.run_frames(1);
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.run_frames(2);
    assert!(!h.app.quit_coordinator.is_active(), "cancel starts no quit");
    assert!(h.text_editor_mut(pane).open_buffer().dirty, "nothing lost");
    h.text_editor_mut(pane).test_discard_unsaved();
    h.app.quit_coordinator.queue_update_restart();
    h.run_frames(1);
    assert_eq!(
        h.app.quit_coordinator.reason(),
        Some(crate::app::quit::ExitReason::UpdateRestart),
        "Restart again proceeds once nothing is unsaved"
    );
}

/// Stint 1538 part 1, guard (passes on alpha too): with nothing unsaved and
/// no working agent, the update restart starts at once, as before.
#[test]
fn update_restart_with_nothing_unsaved_starts_at_once() {
    crate::app::quit::test_restart_scheduler::take();
    let (_dir, _path, mut h, _pane) = unsaved_editor_fixture();
    h.app.quit_coordinator.queue_update_restart();
    h.run_frames(1);
    assert_eq!(
        h.app.quit_coordinator.reason(),
        Some(crate::app::quit::ExitReason::UpdateRestart)
    );
}

/// Stint 1538 part 1: a working agent raises the normal confirmation, and
/// confirming it restarts into the update rather than just quitting.
#[test]
fn update_restart_with_a_working_agent_confirms_then_restarts() {
    use plexi_protocol::{AgentState, PaneAgentState};
    crate::app::quit::test_restart_scheduler::take();
    let mut h = HostHarness::new();
    let id = h.add_focused_terminal();
    h.app.windows[0]
        .panes
        .get_mut(&id)
        .unwrap()
        .set_agent(Some(PaneAgentState {
            pane_id: id,
            state: AgentState::Working,
            agent: "codex".into(),
            detail: None,
            session_id: None,
        }));
    h.app
        .update_status
        .apply(crate::host::update_status::UpdateEvent::Ready {
            version: "9.9.9".into(),
        });
    h.app.quit_coordinator.queue_update_restart();
    h.run_frames(1);
    assert!(
        h.app.quit_coordinator.confirming_agents(),
        "the working-agent confirmation opens"
    );
    assert!(!h.app.quit_coordinator.is_active());
    h.app.resolve_quit_confirmation(true);
    assert_eq!(
        h.app.quit_coordinator.reason(),
        Some(crate::app::quit::ExitReason::UpdateRestart),
        "confirming restarts into the update"
    );
}

/// A focused terminal running a working agent, with an update ready.
fn working_agent_with_update_ready() -> HostHarness {
    use plexi_protocol::{AgentState, PaneAgentState};
    let mut h = HostHarness::new();
    let id = h.add_focused_terminal();
    h.app.windows[0]
        .panes
        .get_mut(&id)
        .unwrap()
        .set_agent(Some(PaneAgentState {
            pane_id: id,
            state: AgentState::Working,
            agent: "codex".into(),
            detail: None,
            session_id: None,
        }));
    h.app
        .update_status
        .apply(crate::host::update_status::UpdateEvent::Ready {
            version: "9.9.9".into(),
        });
    h
}

/// Stint 1538 part 1: if the update stops being ready while the working-agent
/// confirmation is open, accepting it restarts nothing and quits nothing.
#[test]
fn update_restart_confirmed_after_the_update_went_away_does_nothing() {
    crate::app::quit::test_restart_scheduler::take();
    let mut h = working_agent_with_update_ready();
    h.app.quit_coordinator.queue_update_restart();
    h.run_frames(1);
    assert!(h.app.quit_coordinator.confirming_agents());
    h.app
        .update_status
        .apply(crate::host::update_status::UpdateEvent::UpToDate { checked_at: 1 });
    h.app.resolve_quit_confirmation(true);
    assert!(
        !h.app.quit_coordinator.is_active(),
        "nothing to restart into"
    );
    assert!(!h.app.quit_coordinator.is_active());
}

/// Stint 1538 part 1: cancelling the working-agent confirmation raised by
/// "Restart to update" clears it; the update stays ready, and a later
/// ordinary quit confirmation is a plain quit.
#[test]
fn update_restart_confirmation_cancelled_leaves_an_ordinary_quit_plain() {
    let mut h = working_agent_with_update_ready();
    h.app.quit_coordinator.queue_update_restart();
    h.run_frames(1);
    assert!(h.app.quit_coordinator.confirming_agents());
    h.app.resolve_quit_confirmation(false);
    assert!(
        !h.app.quit_coordinator.confirming_agents(),
        "cancel clears the confirmation"
    );
    assert!(
        h.app.update_status.ready().is_some(),
        "the update stays ready"
    );
    assert!(!h.app.prepare_user_quit(), "an ordinary quit asks too");
    h.app.resolve_quit_confirmation(true);
    assert_eq!(
        h.app.quit_coordinator.reason(),
        Some(crate::app::quit::ExitReason::WindowClosed),
        "a later ordinary quit stays a quit"
    );
}

/// Stint 1538 part 1: a restart whose first save failed leaves the UI live
/// until its retry. An edit made in between is asked about before the retry
/// saves and schedules the restart, as a desktop quit's retry already does.
#[test]
fn update_restart_retry_asks_about_an_edit_made_after_a_failed_save() {
    let (_dir, _path, mut h, pane) = unsaved_editor_fixture();
    let workspace = crate::workspace::workspace_path_in(h.profile_dir());
    std::fs::create_dir_all(workspace.parent().unwrap()).unwrap();
    std::fs::write(&workspace, b"invalid workspace").unwrap();
    h.app
        .request_quit(crate::app::quit::ExitReason::UpdateRestart);
    let scheduled = std::cell::Cell::new(0);
    assert!(!h
        .app
        .service_quit_with_restart(&eframe::Frame::_new_kittest(), || {
            scheduled.set(scheduled.get() + 1);
            Ok(())
        }));
    assert!(h.app.quit_coordinator.retry_pending(), "the save failed");
    // The UI is live: the person edits, and the save cause clears.
    h.text_editor_mut(pane)
        .test_set_unsaved("typed during the retry");
    std::fs::remove_file(&workspace).unwrap();
    h.app.quit_coordinator.make_retry_due();
    h.app
        .service_quit_with_restart(&eframe::Frame::_new_kittest(), || {
            scheduled.set(scheduled.get() + 1);
            Ok(())
        });
    assert_eq!(scheduled.get(), 0, "no restart was scheduled over the edit");
    assert!(!h.app.quit_coordinator.is_active(), "the retry was refused");
    assert_eq!(
        h.text_editor_mut(pane).open_buffer().text,
        "typed during the retry"
    );
    h.text_editor_mut(pane).test_discard_unsaved();
}

#[test]
fn unsaved_dialog_desktop_quit_targets_dirty_pane() {
    let (_dir, path, mut h, pane) = unsaved_editor_fixture();
    h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
    assert!(!h.app.prepare_user_quit());
    h.run_frames(2);
    assert_eq!(h.app.focused_pane_id(), Some(pane));
    assert_eq!(
        h.app.focus_stack.top().as_ref().map(|k| k.name()),
        Some("UnsavedChanges")
    );
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.run_frames(2);
    assert!(!h.app.quit_coordinator.is_active());
    assert!(h.app.focus_stack.is_empty());
    assert!(h.text_editor_mut(pane).open_buffer().dirty);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original bytes\n");
    h.text_editor_mut(pane).test_discard_unsaved();
}

fn tap_keyboard_quit(h: &mut HostHarness) {
    let modifiers = egui::Modifiers::COMMAND;
    h.frame(egui::RawInput {
        modifiers,
        events: [true, false]
            .map(|pressed| egui::Event::Key {
                key: egui::Key::Q,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            })
            .into(),
        ..Default::default()
    });
}

/// Cmd+Q until the first unsaved-editor prompt opens: three presses with the
/// quit confirmation on, one with it off (stint 1924).
fn open_keyboard_quit_editor_prompt(h: &mut HostHarness) {
    let presses = if h.app.confirm_quit() { 3 } else { 1 };
    for press in 1..=presses {
        assert_ne!(
            h.app.focus_stack.top(),
            Some(crate::app::FocusKind::UnsavedChanges),
            "no save prompt before press {press}"
        );
        tap_keyboard_quit(h);
        h.run_frames(2);
    }
    assert_eq!(
        h.app.focus_stack.top(),
        Some(crate::app::FocusKind::UnsavedChanges)
    );
    assert!(!h.app.quit_coordinator.is_active());
    assert_eq!(h.app.quit_coordinator.keyboard_presses(), 0);
}

fn answer_editor_prompt(h: &mut HostHarness, answer: egui::Key) {
    let modifiers = if answer == egui::Key::S {
        egui::Modifiers::COMMAND
    } else {
        egui::Modifiers::NONE
    };
    // No frames after: an accepted quit would run the real exit.
    h.press_key(answer, modifiers);
}

fn answer_keyboard_quit_editor_prompt(h: &mut HostHarness, answer: egui::Key) {
    open_keyboard_quit_editor_prompt(h);
    answer_editor_prompt(h, answer);
}

fn disable_quit_confirmation(h: &mut HostHarness) {
    // Navigating to the dirty editor reloads config from the test profile.
    std::fs::write(
        h.profile_dir().join("config.toml"),
        "confirm_quit = false\n",
    )
    .unwrap();
    h.app.reload_config();
}

/// Opens a second text editor beside the fixture's, returning its file and pane.
fn open_second_editor(h: &mut HostHarness, dir: &std::path::Path) -> (std::path::PathBuf, PaneId) {
    let path = dir.join("other.txt");
    std::fs::write(&path, "original bytes\n").unwrap();
    let existing_panes = h.state().open_panes;
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new(
            path.clone(),
        )),
        crate::app::permissions::PluginPermissions::builtin(),
        dir.to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane = h
        .state()
        .open_panes
        .into_iter()
        .find(|id| !existing_panes.contains(id))
        .expect("the second editor opens a new pane");
    h.run_frames(2);
    (path, pane)
}

#[test]
fn keyboard_quit_asks_about_unsaved_editors_only_after_the_third_press() {
    for (answer, expected) in [
        (egui::Key::S, "unsaved edits"),
        (egui::Key::D, "original bytes\n"),
    ] {
        let (_dir, path, mut h, pane) = unsaved_editor_fixture();
        h.app.config.confirm_quit = Some(true);
        h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
        tap_keyboard_quit(&mut h);
        h.run_frames(2);
        assert_eq!(h.app.quit_coordinator.keyboard_presses(), 1);
        assert!(
            h.app.focus_stack.is_empty(),
            "one Cmd+Q opens no save prompt"
        );
        // The press window lapses: a lone Cmd+Q leaves nothing behind.
        h.app
            .quit_coordinator
            .age_keyboard_presses(std::time::Duration::from_secs(2));
        h.run_frames(1);
        assert_eq!(h.app.quit_coordinator.keyboard_presses(), 0);

        answer_keyboard_quit_editor_prompt(&mut h, answer);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert!(
            h.app.quit_coordinator.is_active(),
            "answering the last prompt quits; answer={answer:?}"
        );
    }
}

#[test]
fn keyboard_quit_cascades_through_every_unsaved_editor() {
    let (dir, path, mut h, pane) = unsaved_editor_fixture();
    h.app.config.confirm_quit = Some(true);
    let (other_path, other_pane) = open_second_editor(&mut h, dir.path());
    h.text_editor_mut(pane).test_set_unsaved("edited");
    h.text_editor_mut(other_pane).test_set_unsaved("edited");

    open_keyboard_quit_editor_prompt(&mut h);
    let first = h
        .app
        .focused_pane_id()
        .expect("the prompt focuses its editor");
    answer_editor_prompt(&mut h, egui::Key::S);
    h.run_frames(2);
    let second = h
        .app
        .focused_pane_id()
        .expect("the next prompt focuses its editor");
    assert_ne!(
        first, second,
        "the second prompt belongs to the other editor"
    );
    assert_eq!(
        h.app.focus_stack.top(),
        Some(crate::app::FocusKind::UnsavedChanges)
    );
    assert!(!h.app.quit_coordinator.is_active());
    answer_editor_prompt(&mut h, egui::Key::D);
    assert!(h.app.quit_coordinator.is_active(), "the last answer quits");
    let (saved, discarded) = if first == pane {
        (&path, &other_path)
    } else {
        (&other_path, &path)
    };
    assert_eq!(std::fs::read_to_string(saved).unwrap(), "edited");
    assert_eq!(
        std::fs::read_to_string(discarded).unwrap(),
        "original bytes\n"
    );
}

#[test]
fn keyboard_quit_cancel_at_the_second_prompt_keeps_both_editors_open() {
    let (dir, path, mut h, pane) = unsaved_editor_fixture();
    h.app.config.confirm_quit = Some(true);
    let (other_path, other_pane) = open_second_editor(&mut h, dir.path());
    h.text_editor_mut(pane).test_set_unsaved("edited");
    h.text_editor_mut(other_pane).test_set_unsaved("edited");

    answer_keyboard_quit_editor_prompt(&mut h, egui::Key::D);
    h.run_frames(2);
    assert_eq!(
        h.app.focus_stack.top(),
        Some(crate::app::FocusKind::UnsavedChanges)
    );
    let second = h.app.focused_pane_id().unwrap();
    answer_editor_prompt(&mut h, egui::Key::Escape);
    h.run_frames(2);
    assert!(h.app.focus_stack.is_empty());
    assert!(!h.app.quit_coordinator.is_active());
    assert_eq!(h.app.quit_coordinator.keyboard_presses(), 0);
    assert!(h.app.windows[0].panes.contains_key(&pane));
    assert!(h.app.windows[0].panes.contains_key(&other_pane));
    let (second_path, first_pane) = if second == pane {
        (&path, other_pane)
    } else {
        (&other_path, pane)
    };
    assert!(!h.text_editor_mut(first_pane).open_buffer().dirty);
    let buffer = h.text_editor_mut(second).open_buffer();
    assert!(buffer.dirty, "the cancelled editor keeps its changes");
    assert_eq!(buffer.text, "edited");
    assert_eq!(
        std::fs::read_to_string(second_path).unwrap(),
        "original bytes\n"
    );

    tap_keyboard_quit(&mut h);
    h.run_frames(2);
    assert_eq!(
        h.app.quit_coordinator.keyboard_presses(),
        1,
        "a new quit starts at one press"
    );
    assert!(h.app.focus_stack.is_empty());
}

#[test]
fn keyboard_quit_cancel_at_editor_prompt_keeps_dirty_editor_open() {
    let (_dir, path, mut h, pane) = unsaved_editor_fixture();
    h.app.config.confirm_quit = Some(true);
    h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
    answer_keyboard_quit_editor_prompt(&mut h, egui::Key::Escape);
    assert!(h.app.focus_stack.is_empty());
    assert!(!h.app.quit_coordinator.is_active());
    assert_eq!(h.app.quit_coordinator.keyboard_presses(), 0);
    assert_eq!(h.app.focused_pane_id(), Some(pane));
    let buffer = h.text_editor_mut(pane).open_buffer();
    assert!(buffer.dirty);
    assert_eq!(buffer.text, "unsaved edits");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original bytes\n");
}

#[test]
fn keyboard_quit_cancel_while_counting_presses_never_prompts() {
    let (_dir, path, mut h, pane) = unsaved_editor_fixture();
    h.app.config.confirm_quit = Some(true);
    h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
    tap_keyboard_quit(&mut h);
    tap_keyboard_quit(&mut h);
    assert_eq!(h.app.quit_coordinator.keyboard_presses(), 2);
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.run_frames(2);
    assert_eq!(h.app.quit_coordinator.keyboard_presses(), 0);
    assert!(h.app.focus_stack.is_empty());
    assert!(!h.app.quit_coordinator.is_active());
    let buffer = h.text_editor_mut(pane).open_buffer();
    assert!(buffer.dirty);
    assert_eq!(buffer.text, "unsaved edits");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original bytes\n");

    tap_keyboard_quit(&mut h);
    assert_eq!(
        h.app.quit_coordinator.keyboard_presses(),
        1,
        "a new quit starts at one press"
    );
}

#[test]
fn keyboard_quit_with_confirmation_disabled_exits_after_editor_answer() {
    for (answer, expected) in [
        (egui::Key::S, "unsaved edits"),
        (egui::Key::D, "original bytes\n"),
    ] {
        let (_dir, path, mut h, pane) = unsaved_editor_fixture();
        disable_quit_confirmation(&mut h);
        h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
        answer_keyboard_quit_editor_prompt(&mut h, answer);
        assert!(!h.app.confirm_quit());
        assert!(h.app.quit_coordinator.is_active(), "answer={answer:?}");
        assert_eq!(h.app.quit_coordinator.keyboard_presses(), 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    }
}

#[test]
fn unsaved_dialog_failed_save_keeps_pending_close_and_buffer() {
    let (_dir, path, mut h, pane) = unsaved_editor_fixture();
    h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    h.app.close_focused_view();
    h.run_frames(2);
    h.press_key(egui::Key::S, egui::Modifiers::COMMAND);
    h.run_frames(2);
    assert!(h.app.windows[0].panes.contains_key(&pane));
    assert_eq!(
        h.app.focus_stack.top().as_ref().map(|k| k.name()),
        Some("UnsavedChanges")
    );
    assert_eq!(h.text_editor_mut(pane).open_buffer().text, "unsaved edits");
    assert!(h.text_editor_mut(pane).open_buffer().dirty);
    h.press_key(egui::Key::D, egui::Modifiers::NONE);
    h.run_frames(2);
    assert!(!h.app.windows[0].panes.contains_key(&pane));
    assert!(path.is_dir());
}

#[test]
fn unsaved_dialog_conflicted_close_requires_explicit_overwrite() {
    let (_dir, path, mut h, pane) = unsaved_editor_fixture();
    h.text_editor_mut(pane).test_set_unsaved("unsaved edits");
    std::fs::write(&path, "external edits").unwrap();
    h.text_editor_mut(pane).test_check_disk();
    h.app.close_focused_view();
    h.run_frames(2);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "external edits");
    h.press_key(egui::Key::S, egui::Modifiers::COMMAND);
    h.run_frames(2);
    assert!(!h.app.windows[0].panes.contains_key(&pane));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "unsaved edits");
}

fn gate_note_semantics(h: &HostHarness, pane_id: PaneId) -> serde_json::Value {
    h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| pane.runtime.semantic_details())
        .expect("notes semantic details")
}

#[test]
fn editor_gate_keyboard_quit_waits_for_unsaved_conflict_then_resumes() {
    let mut h = HostHarness::new();
    disable_quit_confirmation(&mut h);
    let tmp = tempfile::tempdir().unwrap();
    let pane = open_gate_note(&mut h, tmp.path(), "seed");
    h.text_editor_mut(pane).test_set_unsaved("my poem");
    std::fs::write(tmp.path().join("gate-note.md"), "agent version").unwrap();
    h.text_editor_mut(pane).test_check_disk();
    h.press_key(egui::Key::Q, egui::Modifiers::COMMAND);
    assert!(
        !h.app.quit_coordinator.is_active(),
        "quit must ask before losing a conflicted buffer"
    );
    assert_eq!(h.app.quit_coordinator.keyboard_presses(), 0);
    assert_eq!(gate_note_semantics(&h, pane)["source_text"], "my poem");
    // macOS can also send a viewport close for the same Cmd+Q. The open
    // editor prompt still owns the decision.
    let mut input = egui::RawInput::default();
    input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    h.frame(input);
    assert!(!h.app.quit_coordinator.is_active());
    assert_eq!(h.app.quit_coordinator.keyboard_presses(), 0);
    h.press_key(egui::Key::D, egui::Modifiers::NONE);
    assert!(h.app.windows[0].panes.contains_key(&pane));
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("gate-note.md")).unwrap(),
        "agent version"
    );
    assert!(h.app.focus_stack.is_empty());
    assert!(h.app.quit_coordinator.is_active());
    assert_eq!(
        h.app.quit_coordinator.reason(),
        Some(crate::app::quit::ExitReason::WindowClosed)
    );
}

#[test]
fn editor_gate_quit_requires_a_fresh_enter_for_each_dirty_editor() {
    let (dir, path, mut h, pane) = unsaved_editor_fixture();
    // Observe each delivery before a layout retry can service an accepted quit.
    h.ctx
        .options_mut(|options| options.max_passes = std::num::NonZeroUsize::MIN);
    disable_quit_confirmation(&mut h);
    let (other_path, other_pane) = open_second_editor(&mut h, dir.path());
    h.text_editor_mut(pane).test_set_unsaved("edited");
    h.text_editor_mut(other_pane).test_set_unsaved("edited");

    h.press_key(egui::Key::Q, egui::Modifiers::COMMAND);
    h.run_frames(2);
    assert_eq!(
        h.app.focus_stack.top(),
        Some(crate::app::FocusKind::UnsavedChanges)
    );
    let (first_path, second_path, second_pane) = if h.app.focused_pane_id() == Some(pane) {
        (&path, &other_path, other_pane)
    } else {
        assert_eq!(h.app.focused_pane_id(), Some(other_pane));
        (&other_path, &path, pane)
    };
    let enter = |pressed, repeat| egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    };

    h.frame(enter(true, false));
    h.run_frames(2);
    assert_eq!(std::fs::read_to_string(first_path).unwrap(), "edited");
    assert_eq!(h.app.focused_pane_id(), Some(second_pane));
    assert_eq!(
        h.app.focus_stack.top(),
        Some(crate::app::FocusKind::UnsavedChanges)
    );

    for _ in 0..2 {
        h.frame(enter(true, true));
        assert_eq!(
            std::fs::read_to_string(second_path).unwrap(),
            "original bytes\n",
            "held Return must not save the second editor"
        );
        assert_eq!(
            h.app.focus_stack.top(),
            Some(crate::app::FocusKind::UnsavedChanges)
        );
        assert!(!h.app.quit_coordinator.is_active());
    }

    h.frame(enter(false, false));
    assert_eq!(
        h.app.focus_stack.top(),
        Some(crate::app::FocusKind::UnsavedChanges)
    );
    h.frame(enter(true, false));
    assert_eq!(std::fs::read_to_string(second_path).unwrap(), "edited");
    assert!(h.app.focus_stack.is_empty());
    assert!(h.app.quit_coordinator.is_active());
}

#[test]
fn editor_gate_prose_after_conflict_prompt_preserves_both_versions() {
    let mut h = HostHarness::new();
    let tmp = tempfile::tempdir().unwrap();
    let pane = open_gate_note(&mut h, tmp.path(), "seed");
    h.text_editor_mut(pane).test_set_unsaved("my whole poem");
    let path = tmp.path().join("gate-note.md");
    std::fs::write(&path, "agent version").unwrap();
    h.text_editor_mut(pane).test_check_disk();
    h.press_key(egui::Key::S, egui::Modifiers::COMMAND);
    h.run_frames(2);
    assert_eq!(
        h.app.focus_stack.top().as_ref().map(|kind| kind.name()),
        Some("UnsavedChanges")
    );
    assert_eq!(
        gate_note_semantics(&h, pane)["source_text"],
        "my whole poem"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "agent version");
    // Modal prompts require explicit Cancel before prose reaches the editor.
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.run_frames(2);
    assert!(h.app.focus_stack.is_empty());
    assert!(h.text_editor_mut(pane).open_buffer().dirty);
    h.frame(egui::RawInput {
        events: vec![
            egui::Event::Key {
                key: egui::Key::R,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("r".into()),
        ],
        ..Default::default()
    });
    let text = gate_note_semantics(&h, pane)["source_text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        text.contains("my whole poem"),
        "typing R after Cancel must not reload: {text}"
    );
    assert_eq!(
        text.len(),
        "my whole poem".len() + 1,
        "typed character must survive"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "agent version");
}

#[test]
fn editor_gate_paste_preserves_literal_text_and_is_one_undo_step() {
    let mut h = HostHarness::new();
    let tmp = tempfile::tempdir().unwrap();
    let pane_id = open_gate_note(&mut h, tmp.path(), "");
    let text = "# Heading\nline\\n literal\n\tindent";
    let response = crate::testing::reply::expect("paste");
    h.inject_ipc(
        serde_json::from_value(serde_json::json!({
            "type": "send_to_pane", "pane_id": pane_id, "text": text,
            "paste": true, "response_file": response,
        }))
        .unwrap(),
    );
    h.run_frames(2);
    assert_eq!(crate::testing::reply::json(&response)["ok"], true);
    assert_eq!(gate_note_semantics(&h, pane_id)["source_text"], text);
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "cmd+z".into(),
        response_file: None,
    });
    h.run_frames(2);
    assert_eq!(gate_note_semantics(&h, pane_id)["source_text"], "");
}

#[test]
fn editor_gate_pane_state_captures_rendered_text_with_experiments_off() {
    let mut h = HostHarness::new();
    let _experiments = crate::release::set_test_experiments(&[]);
    // Recreate native startup, removing the harness's eager semantic capture.
    h.app.ctx.disable_accesskit();
    crate::app::configure_native_semantics(&h.app.ctx);
    let tmp = tempfile::tempdir().unwrap();
    let pane_id = open_gate_note(&mut h, tmp.path(), "Core semantic paragraph");
    let query = |name: &str| {
        let response = crate::testing::reply::expect(name);
        let request = HostRequest::GetPaneState {
            pane_id,
            response_file: response.clone(),
            stale_after_secs: None,
            capture_lines: None,
        };
        (response, request)
    };
    let (activating, request) = query("core-semantic-activate");
    h.inject_ipc(request);
    h.run_frames(3);
    assert!(
        crate::testing::reply::take(&activating).is_some(),
        "the activating query answered"
    );
    let (response, request) = query("core-semantic");
    h.inject_ipc(request);
    h.run_frames(1);
    let state = crate::testing::reply::json(&response);
    assert!(
        state["semantic"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| {
                node["role"] == "paragraph" && node["value"] == "Core semantic paragraph"
            }),
        "missing rendered paragraph: {state}"
    );
    assert!(!crate::release::feature_enabled(
        crate::release::ReleaseFeature::Accessibility
    ));
}

/// Char offset of `cursor` within `text` (the notes semantic `caret` unit).
fn gate_char_offset(text: &str, cursor: crate::editor::Cursor) -> usize {
    let mut offset = 0;
    for (index, line) in text.split('\n').enumerate() {
        if index == cursor.line {
            return offset + cursor.column;
        }
        offset += line.chars().count() + 1;
    }
    offset + cursor.column
}

/// Drives a representative subset of the editor gate matrix through the real
/// installed-host input paths (`SendToPane` text + `KeyPane` combos against a
/// production builtin Notes pane) and asserts the pane's semantic JSON agrees
/// with the pure-model expectations after every step.
#[test]
fn editor_gate_harness_matrix() {
    let cases = crate::editor::gate::gate_cases();
    for name in GATE_HARNESS_CASES {
        let case = cases
            .iter()
            .find(|case| case.name == *name)
            .unwrap_or_else(|| panic!("gate case {name:?} missing from gate_cases()"));
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut h = HostHarness::new();
        let pane_id = open_gate_note(&mut h, tmp.path(), case.initial);

        for (index, command) in case.commands.iter().enumerate() {
            let inputs = gate_host_inputs_for(command).unwrap_or_else(|| {
                panic!("case {name:?} command[{index}] {command:?} is not host-expressible")
            });
            for (sub, input) in inputs.into_iter().enumerate() {
                let response = crate::testing::reply::expect(&format!("gate-{name}-{index}-{sub}"));
                match input {
                    GateHostInput::Text(text) => h.inject_ipc(HostRequest::SendToPane {
                        generated_operation_id: false,
                        paste: false,
                        pane_id,
                        text,
                        submit: false,
                        response_file: Some(response.clone()),
                        operation_id: None,
                    }),
                    GateHostInput::Key(key) => h.inject_ipc(HostRequest::KeyPane {
                        pane_id,
                        key,
                        response_file: Some(response.clone()),
                    }),
                };
                h.run_frames(2);
                assert_eq!(
                    crate::testing::reply::json(&response)["ok"],
                    true,
                    "case {name:?} command[{index}] host input failed"
                );
            }
        }

        let state = gate_note_semantics(&h, pane_id);
        assert_eq!(
            state["source_text"].as_str(),
            Some(case.expect.text),
            "case {name:?}: host-driven text diverged from the gate expectation; state={state}"
        );
        if let Some(cursor) = case.expect.cursor {
            assert_eq!(
                state["caret"].as_u64(),
                Some(gate_char_offset(case.expect.text, cursor) as u64),
                "case {name:?}: caret mismatch; state={state}"
            );
        }
        if let Some(depth) = case.expect.undo_depth {
            assert_eq!(
                state["undo_available"].as_bool(),
                Some(depth > 0),
                "case {name:?}: undo_available mismatch; state={state}"
            );
        }
        if let Some(can_redo) = case.expect.can_redo {
            assert_eq!(
                state["redo_available"].as_bool(),
                Some(can_redo),
                "case {name:?}: redo_available mismatch; state={state}"
            );
        }
    }
}

/// Host-only editor gate surfaces the pure matrix cannot cover: pointer caret
/// placement, Live Preview toggling, save success and failure reporting, and
/// drop accept/reject — all through production dispatch paths.
#[test]
fn editor_gate_host_surfaces() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let body: String = (0..30).map(|i| format!("gate line {i}\n")).collect();
    let pane_id = open_gate_note(&mut h, tmp.path(), &body);

    // Pointer caret placement through the production click path.
    let response = crate::testing::reply::expect("gate-click");
    h.inject_click(pane_id, 60.0, 120.0, "left", Some(response.clone()));
    h.run_frames(3);
    assert_eq!(crate::testing::reply::json(&response)["ok"], true);
    let state = gate_note_semantics(&h, pane_id);
    assert!(
        state["caret"].as_u64().expect("caret") > 0,
        "click must move the caret off offset 0; state={state}"
    );

    // The production semantic commit path (accesskit → SemanticPaneState in
    // view_pane::render, the exact state `plexi pane state` serves live) must
    // carry the editor's rendered text so `rendered_text_contains` scene
    // assertions are truthful against an installed host.
    let semantic = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .expect("notes pane")
        .semantic_state();
    assert!(
        semantic.nodes.iter().any(|node| {
            node.role == "paragraph"
                && node
                    .value
                    .as_deref()
                    .is_some_and(|value| value.contains("gate line 0"))
        }),
        "pane semantic nodes must include per-row rendered editor text; nodes={:?}",
        semantic.nodes
    );

    // Live Preview toggle through the plugin's real key handler.
    assert_eq!(state["preview_mode"].as_str(), Some("live_preview"));
    let response = crate::testing::reply::expect("gate-toggle");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "cmd+g".to_string(),
        response_file: Some(response.clone()),
    });
    h.run_frames(2);
    assert_eq!(crate::testing::reply::json(&response)["ok"], true);
    let state = gate_note_semantics(&h, pane_id);
    assert_eq!(state["preview_mode"].as_str(), Some("source"));

    // Cmd+S on a dirty buffer saves and reports ok (on a clean one it is a
    // no-op, so dirty the buffer first).
    let response = crate::testing::reply::expect("gate-save-text");
    h.inject_ipc(HostRequest::SendToPane {
        generated_operation_id: false,
        paste: false,
        pane_id,
        text: "!".to_string(),
        submit: false,
        response_file: Some(response.clone()),
        operation_id: None,
    });
    h.run_frames(2);
    assert_eq!(crate::testing::reply::json(&response)["ok"], true);
    let response = crate::testing::reply::expect("gate-save");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "cmd+s".to_string(),
        response_file: Some(response.clone()),
    });
    h.run_frames(2);
    assert_eq!(crate::testing::reply::json(&response)["ok"], true);
    let state = gate_note_semantics(&h, pane_id);
    assert_eq!(state["last_save_result"].as_str(), Some("ok"));

    // Drop accept: a real decodable image lands as an assets/ reference.
    let png = tmp.path().join("pic.png");
    image::RgbaImage::new(2, 2)
        .save(&png)
        .expect("write fixture png");
    let response = crate::testing::reply::expect("gate-drop-accept");
    h.inject_ipc(HostRequest::DropFile {
        pane_id,
        path_or_url: png.to_string_lossy().into_owned(),
        response_file: response.clone(),
    });
    h.run_frames(2);
    let drop_response = crate::testing::reply::json(&response);
    assert!(
        drop_response.get("error").is_none(),
        "image drop must be accepted: {drop_response:?}"
    );
    let state = gate_note_semantics(&h, pane_id);
    assert_eq!(
        state["last_drop_result"]["result"].as_str(),
        Some("accepted")
    );
    assert!(
        state["source_text"]
            .as_str()
            .is_some_and(|text| text.contains("![](assets/")),
        "accepted drop must insert an assets/ reference; state={state}"
    );

    // Drop reject: undecodable content reports a semantic rejection.
    let junk = tmp.path().join("junk.png");
    std::fs::write(&junk, b"not an image").expect("write junk");
    let response = crate::testing::reply::expect("gate-drop-reject");
    h.inject_ipc(HostRequest::DropFile {
        pane_id,
        path_or_url: junk.to_string_lossy().into_owned(),
        response_file: response.clone(),
    });
    h.run_frames(2);
    assert!(crate::testing::reply::json(&response)["error"]
        .as_str()
        .is_some_and(|error| error.contains("not a decodable image")));
    let state = gate_note_semantics(&h, pane_id);
    assert_eq!(
        state["last_drop_result"]["result"].as_str(),
        Some("rejected")
    );
}

/// Save failure must surface through the host path: Cmd+S against a note
/// whose parent is blocked by a plain file reports `last_save_result` as an
/// error while the buffer stays dirty.
#[test]
fn editor_gate_save_failure_reports_error_semantically() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().expect("tempdir");
    let note_dir = tmp.path().join("note-dir");
    std::fs::create_dir_all(&note_dir).expect("create note dir");
    let mut h = HostHarness::new();
    let pane_id = open_gate_note(&mut h, &note_dir, "seed ");

    let response = crate::testing::reply::expect("gate-save-fail-text");
    h.inject_ipc(HostRequest::SendToPane {
        generated_operation_id: false,
        paste: false,
        pane_id,
        text: "unsaveable".to_string(),
        submit: false,
        response_file: Some(response.clone()),
        operation_id: None,
    });
    h.run_frames(2);
    assert_eq!(crate::testing::reply::json(&response)["ok"], true);

    // Make the note's directory unwritable so the atomic save (temp file in
    // the same directory) fails.
    std::fs::set_permissions(&note_dir, std::fs::Permissions::from_mode(0o555))
        .expect("make note dir read-only");
    let response = crate::testing::reply::expect("gate-save-fail-key");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "cmd+s".to_string(),
        response_file: Some(response.clone()),
    });
    h.run_frames(2);
    assert_eq!(crate::testing::reply::json(&response)["ok"], true);
    let state = gate_note_semantics(&h, pane_id);
    assert!(
        state["last_save_result"]
            .as_str()
            .is_some_and(|result| result.starts_with("error:")),
        "failed save must report an error result; state={state}"
    );
    assert_eq!(
        state["dirty"].as_bool(),
        Some(true),
        "failed save must stay dirty for retry; state={state}"
    );

    // Restore write access so the pane's Drop-flush retry succeeds at
    // teardown (and the tempdir can be cleaned up).
    std::fs::set_permissions(&note_dir, std::fs::Permissions::from_mode(0o755))
        .expect("restore note dir permissions");
}

/// `plexi host log` / `HostRequest::LogMarker` must land in the host process
/// (the owner of the channel logger) and acknowledge through the response
/// file — the mechanism installed release gates use to leave start/finish
/// summaries in `~/.plexi-<channel>/plexi.log`.
#[test]
fn host_log_marker_dispatches_and_acknowledges() {
    let mut h = HostHarness::new();
    let response = crate::testing::reply::expect("log-marker");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::LogMarker {
            source: "editor_gate".to_string(),
            message: "started scenes=9\nsecond line flattened".to_string(),
            response_file: Some(response.clone()),
        },
    );
    assert_eq!(crate::testing::reply::json(&response)["ok"], true);
}
