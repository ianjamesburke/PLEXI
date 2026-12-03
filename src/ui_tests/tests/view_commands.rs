//! Stint 1937: registry commands that target the focused view. The Explorer's
//! no-input actions are listed in Cmd+P while an Explorer invokes it, act on
//! the Explorer (and its folder and selection) captured when the palette
//! opened, and refuse by name once that Explorer is gone.

use super::*;
use crate::host::keys::Action;
use plexi_host_model::picker::InputOrigin;

const COPY_PATH_ROW: &str = "commands:explorer/copy-path";

pub(super) fn explorer(
    app: &mut crate::app::PlexiApp,
    pane: u64,
) -> &mut crate::file_browser::FileBrowserView {
    let ViewRuntime::Builtin(view) = &mut app
        .windows
        .iter_mut()
        .find_map(|window| window.panes.get_mut(&pane))
        .and_then(|pane| pane.as_view_mut())
        .expect("Explorer pane")
        .runtime
    else {
        panic!("pane {pane} is not a builtin view");
    };
    view.as_any_mut()
        .downcast_mut::<crate::file_browser::FileBrowserView>()
        .expect("FileBrowserView")
}

/// A folder holding one file, and an Explorer over it with that file selected.
pub(super) fn open_explorer(
    h: &mut PlexiUiHarness,
    name: &str,
) -> (tempfile::TempDir, std::path::PathBuf, u64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join(name);
    std::fs::write(&file, b"contents").expect("write fixture");
    let before: Vec<u64> = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .keys()
            .copied()
            .collect()
    });
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    let pane = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .keys()
            .copied()
            .find(|id| !before.contains(id))
            .expect("the new Explorer pane")
    });
    (dir, file, pane)
}

pub(super) fn open_palette_with_query(h: &mut PlexiUiHarness, query: &str) {
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(2);
    for ch in query.chars() {
        if ch != ' ' {
            if let Some(key) = egui::Key::from_name(&ch.to_string()) {
                h.harness().key_press(key);
            }
        }
        h.harness()
            .input_mut()
            .events
            .push(egui::Event::Text(ch.to_string()));
        h.step();
    }
    h.run_steps(2);
}

fn copy_path_target(
    app: &mut crate::app::PlexiApp,
    pane: u64,
) -> crate::host::keys::ViewCommandTarget {
    app.pane_view_commands(pane, crate::host::keys::ViewCommandSet::All)
        .into_iter()
        .find_map(|command| match command.action {
            Action::RunViewCommand(target) if target.command == "explorer/copy-path" => {
                Some(target)
            }
            _ => None,
        })
        .expect("the Explorer offers Copy Path")
}

/// Real keys: Cmd+P in Explorer A lists the Explorer's commands, and Enter
/// on Copy Path acts on A's selection even though Explorer B opened later.
/// A target captured from A still acts on A after focus moves to B.
#[test]
fn explorer_palette_command_acts_on_the_explorer_focused_when_the_palette_opened() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_a_dir, a_file, a) = open_explorer(&mut h, "alpha.txt");
    let (_b_dir, _b_file, b) = open_explorer(&mut h, "bravo.txt");
    h.focus_pane(a).unwrap();
    h.run_steps(2);

    open_palette_with_query(&mut h, "copy path");
    assert_eq!(
        h.with_app(|app| app.palette_selected_key()).as_deref(),
        Some(COPY_PATH_ROW)
    );
    let logs = crate::testing::test_log::capture();
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    let copied = |h: &mut PlexiUiHarness, pane| {
        h.with_app_mut(|app| explorer(app, pane).last_copied_path.clone())
    };
    assert_eq!(copied(&mut h, a), Some(a_file.display().to_string()));
    assert_eq!(
        copied(&mut h, b),
        None,
        "Explorer B must not run A's command"
    );
    assert!(
        logs.lines().iter().any(|line| line
            .contains("command: view dispatch id=explorer/copy-path")
            && line.contains(&format!("pane={a}"))),
        "dispatch is traced with the command id and target pane"
    );

    // The menu route: capture on A, move focus to B, dispatch.
    h.with_app_mut(|app| explorer(app, a).last_copied_path = None);
    let target = h.with_app_mut(|app| copy_path_target(app, a));
    h.focus_pane(b).unwrap();
    h.run_steps(2);
    h.with_app_mut(|app| app.run_view_command(target, InputOrigin::Human, Vec::new()));
    h.run_steps(2);
    assert_eq!(copied(&mut h, a), Some(a_file.display().to_string()));
    assert_eq!(
        copied(&mut h, b),
        None,
        "no retarget to the focused Explorer"
    );
}

/// Closing the invoking Explorer before Enter refuses by name; the other
/// Explorer receives nothing.
#[test]
fn explorer_palette_command_refuses_after_its_explorer_closes() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_b_dir, _b_file, b) = open_explorer(&mut h, "bravo.txt");
    let (_a_dir, _a_file, a) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(a).unwrap();
    h.run_steps(2);

    open_palette_with_query(&mut h, "copy path");
    assert_eq!(
        h.with_app(|app| app.palette_selected_key()).as_deref(),
        Some(COPY_PATH_ROW)
    );
    h.with_app_mut(|app| app.close_pane_by_id(a));
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    let hint = h.with_app(|app| {
        app.attention_queue
            .transient_hint
            .as_ref()
            .map(|(hint, _)| hint.clone())
    });
    assert_eq!(
        hint.as_deref(),
        Some("Copy Path is unavailable: its Explorer closed. Reopen the command palette to try again.")
    );
    assert_eq!(
        h.with_app_mut(|app| explorer(app, b).last_copied_path.clone()),
        None
    );

    // The menu route refuses the same way.
    let (_c_dir, _c_file, c) = open_explorer(&mut h, "charlie.txt");
    let target = h.with_app_mut(|app| copy_path_target(app, c));
    h.with_app_mut(|app| {
        app.attention_queue.transient_hint = None;
        app.close_pane_by_id(c);
        app.run_view_command(target, InputOrigin::Human, Vec::new());
    });
    let hint = h.with_app(|app| {
        app.attention_queue
            .transient_hint
            .clone()
            .map(|(hint, _)| hint)
    });
    assert_eq!(
        hint.as_deref(),
        Some("Copy Path is unavailable: its Explorer closed. Reopen the command palette to try again.")
    );
    assert_eq!(
        h.with_app_mut(|app| explorer(app, b).last_copied_path.clone()),
        None
    );
}

/// Move to Trash from Cmd+P opens the same confirmation as Cmd+Backspace,
/// for the same paths, and trashes nothing on its own.
#[test]
fn explorer_palette_move_to_trash_opens_the_cmd_backspace_confirmation() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, file, a) = open_explorer(&mut h, "plexi-1937-trash.txt");
    h.focus_pane(a).unwrap();
    h.run_steps(2);

    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Backspace);
    h.run_steps(3);
    let by_key = h.with_app_mut(|app| explorer(app, a).pending_trash_paths());
    assert_eq!(by_key, Some(vec![file.clone()]));
    h.harness().key_press(egui::Key::Escape);
    h.run_steps(3);
    assert_eq!(
        h.with_app_mut(|app| explorer(app, a).pending_trash_paths()),
        None
    );

    open_palette_with_query(&mut h, "move to trash");
    assert_eq!(
        h.with_app(|app| app.palette_selected_key()).as_deref(),
        Some("commands:explorer/move-to-trash")
    );
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert_eq!(
        h.with_app_mut(|app| explorer(app, a).pending_trash_paths()),
        by_key,
        "the palette opens the same confirmation as Cmd+Backspace"
    );
    assert!(
        h.harness().query_by_label("Cancel").is_some(),
        "the dialog is shown"
    );
    assert!(file.exists(), "opening the confirmation trashes nothing");
    h.harness().key_press(egui::Key::Escape);
    h.run_steps(3);
    assert!(file.exists());
}

/// The Explorer's commands are listed only while an Explorer invokes the
/// palette; an empty selection leaves them searchable with a reason.
#[test]
fn explorer_commands_are_offered_only_by_an_explorer_with_reasons() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let empty = tempfile::tempdir().expect("tempdir");
    h.open_file_browser(empty.path().to_path_buf());
    h.run_steps(3);
    let (context, explorer_pane) = h.with_app(|app| {
        (
            app.windows[app.active_window].context_id,
            app.active_focused_pane_id().expect("focused Explorer"),
        )
    });
    let offered = h.with_app_mut(|app| app.context_view_commands(context, Some(explorer_pane)));
    let ids: Vec<String> = offered
        .iter()
        .map(|c| c.action.command_id().into_owned())
        .collect();
    for id in [
        "explorer/copy",
        "explorer/cut",
        "explorer/paste",
        "explorer/copy-path",
        "explorer/move-to-trash",
        "explorer/reveal-in-finder",
        "explorer/toggle-hidden",
        "explorer/sort-by-name",
        "explorer/quick-look",
    ] {
        assert!(
            ids.iter().any(|offered| offered == id),
            "{id} missing from {ids:?}"
        );
    }
    let reason = |id: &str| {
        offered
            .iter()
            .find(|c| c.action.command_id() == id)
            .and_then(|c| c.unavailable)
    };
    assert_eq!(reason("explorer/copy"), Some("Select an item first"));
    assert_eq!(reason("explorer/paste"), Some("Copy or cut an item first"));
    assert_eq!(reason("explorer/toggle-hidden"), None);
    let trash = offered
        .iter()
        .find(|c| c.action.command_id() == "explorer/move-to-trash")
        .unwrap();
    assert_eq!(
        trash.chord,
        Some((egui::Modifiers::COMMAND, egui::Key::Backspace)),
        "the row shows the Explorer's own chord"
    );

    let offered = h.with_app_mut(|app| app.context_view_commands(context, None));
    assert!(
        !offered
            .iter()
            .any(|c| c.action.command_id().starts_with("explorer/")),
        "an Explorer that is not the invoking pane offers nothing"
    );
}

/// Visual review: Cmd+P from an Explorer lists its commands with chords.
#[test]
fn screenshot_palette_lists_explorer_commands() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, _file, a) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(a).unwrap();
    h.run_steps(2);
    open_palette_with_query(&mut h, "explorer");
    assert!(h.harness().query_by_label("Copy Path").is_some());
    assert!(h.harness().query_by_label("Move to Trash").is_some());
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// Focus leaving the invoking Explorer before Enter refuses the command
/// (stint 1965 item 2): the refusal names the command and is painted, like
/// the closed-Explorer refusal, and neither Explorer runs it.
#[test]
fn explorer_palette_command_refusal_after_focus_moves_is_visible_and_named() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_b_dir, _b_file, b) = open_explorer(&mut h, "bravo.txt");
    let (_a_dir, _a_file, a) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(a).unwrap();
    h.run_steps(2);

    open_palette_with_query(&mut h, "copy path");
    assert_eq!(
        h.with_app(|app| app.palette_selected_key()).as_deref(),
        Some(COPY_PATH_ROW)
    );
    h.focus_pane(b).unwrap();
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);

    let expected = "Copy Path is unavailable: the pane, window, context or selection changed. Reopen the command palette to try again.";
    let hint = h.with_app(|app| {
        app.attention_queue
            .transient_hint
            .as_ref()
            .map(|(hint, _)| hint.clone())
    });
    assert_eq!(hint.as_deref(), Some(expected));
    let painted = h.harness().output().shapes.iter().any(
        |shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == expected),
    );
    assert!(painted, "the refusal must be on screen");
    for pane in [a, b] {
        assert_eq!(
            h.with_app_mut(|app| explorer(app, pane).last_copied_path.clone()),
            None
        );
    }
}
