//! Stint 1938: the Explorer's Actions button and row menu list its registry
//! command ids (stint 1937) in the host actions menu (stint 1940). The row
//! menu lists only the commands that act on the selection; the Actions
//! button lists every command and is there in an empty folder. Rename opens
//! the F2 dialog, Move to Trash opens the Cmd+Backspace confirmation, and
//! Reveal and Open With Default act on every selected entry.

use super::actions_menu::{ctrl_enter, menu_ids, press, right_click, selected_row_center};
use super::palette_boundary::{add_terminal, PLAIN};
use super::view_commands::{explorer, open_explorer, open_palette_with_query};
use super::*;
use crate::host::keys::ViewCommandSet;

/// The row menu, in `EXPLORER_COMMANDS` order: the commands that act on
/// the selection.
const ROW_MENU: &[&str] = &[
    "explorer/copy",
    "explorer/cut",
    "explorer/copy-path",
    "explorer/duplicate",
    "explorer/rename",
    "explorer/open-with-default",
    "explorer/reveal-in-finder",
    "explorer/quick-look",
    "explorer/move-to-trash",
];

/// Folder-level commands the row menu also lists, after the selection's:
/// they create beside the item (stint 1394).
const ROW_MENU_FOLDER: &[&str] = &["explorer/new-file", "explorer/new-folder"];

/// The Sort choices, at the bottom of every Explorer menu.
const SORTS: &[&str] = &[
    "explorer/sort-by-name",
    "explorer/sort-by-kind",
    "explorer/sort-by-size",
    "explorer/sort-by-modified",
    "explorer/sort-by-created",
    "explorer/sort-by-extension",
    "explorer/sort-by-permissions",
];

/// Folder-level commands: in the Actions menu and Cmd+P, never the row
/// menu (the Sort choices aside).
const FOLDER_ONLY: &[&str] = &[
    "explorer/paste",
    "explorer/back",
    "explorer/forward",
    "explorer/go-to-folder",
    "explorer/filter-folder",
    "explorer/search-subfolders",
    "explorer/toggle-hidden",
    "explorer/toggle-folders-first",
    "explorer/cd-terminal",
];

/// The Actions menu in `EXPLORER_COMMANDS` order with the folder's commands
/// first (stint 1959).
fn actions_order() -> Vec<String> {
    let folder = [
        "explorer/paste",
        "explorer/back",
        "explorer/forward",
        "explorer/new-file",
        "explorer/new-folder",
        "explorer/go-to-folder",
        "explorer/filter-folder",
        "explorer/search-subfolders",
        "explorer/toggle-hidden",
        "explorer/toggle-folders-first",
        "explorer/cd-terminal",
    ];
    folder
        .iter()
        .chain(SORTS)
        .chain(ROW_MENU)
        .map(|id| id.to_string())
        .collect()
}

/// An Explorer over a fresh folder holding `names` (uniquely prefixed so a
/// copy left in the real Trash is never mistaken for this run's), focused,
/// with the first entry selected.
fn explorer_with(
    h: &mut PlexiUiHarness,
    names: &[&str],
) -> (tempfile::TempDir, Vec<std::path::PathBuf>, u64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let stamp = crate::platform::clock::now_nanos();
    let now = std::time::SystemTime::now();
    let files: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(age, name)| {
            let file = dir.path().join(format!("{name}-plexi-1938-{stamp}.txt"));
            std::fs::write(&file, b"x").expect("write fixture");
            // The Explorer lists newest first: keep `names` order on screen.
            std::fs::File::options()
                .write(true)
                .open(&file)
                .and_then(|handle| {
                    handle.set_modified(now - std::time::Duration::from_secs(3600 * age as u64))
                })
                .expect("set fixture mtime");
            file
        })
        .collect();
    let root = dir.path().canonicalize().expect("canonical tempdir");
    h.with_app_mut(|app| app.set_context_root(root, None));
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    let pane = h.with_app(|app| app.active_focused_pane_id().expect("focused Explorer"));
    (dir, files, pane)
}

pub(super) fn click_actions_button(h: &mut PlexiUiHarness) {
    h.harness().get_by_label("Actions \u{2304}").click();
    h.run_steps(3);
}

fn select_all(h: &mut PlexiUiHarness) {
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run_steps(2);
}

fn selection(h: &mut PlexiUiHarness, pane: u64) -> Vec<std::path::PathBuf> {
    h.with_app_mut(|app| explorer(app, pane).selected_paths())
}

fn cursor_id(h: &mut PlexiUiHarness) -> Option<String> {
    h.with_app(|app| {
        let menu = app.actions_menu.as_ref()?;
        Some(menu.entries[menu.cursor?].command_id.clone())
    })
}

/// With the menu open, press Down until `id` is highlighted, then Enter:
/// real keys only.
pub(super) fn run_from_menu(h: &mut PlexiUiHarness, id: &str) {
    for _ in 0..32 {
        if cursor_id(h).as_deref() == Some(id) {
            press(h, egui::Key::Enter);
            return;
        }
        press(h, egui::Key::ArrowDown);
    }
    panic!("{id} is not an enabled row of {:?}", menu_ids(h));
}

/// Why the open menu's `id` row is disabled.
fn menu_reason(h: &mut PlexiUiHarness, id: &str) -> Option<&'static str> {
    h.with_app(|app| {
        app.actions_menu
            .as_ref()
            .expect("an open menu")
            .entries
            .iter()
            .find(|entry| entry.command_id == id)
            .unwrap_or_else(|| panic!("{id} is listed"))
            .unavailable
    })
}

fn all_ids(h: &mut PlexiUiHarness, pane: u64) -> Vec<String> {
    h.with_app_mut(|app| {
        app.pane_view_commands(pane, ViewCommandSet::All)
            .iter()
            .map(|command| command.action.command_id().into_owned())
            .collect()
    })
}

/// The palette's row titles, top to bottom.
fn palette_titles(h: &mut PlexiUiHarness) -> Vec<String> {
    h.with_app(|app| {
        app.host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .expect("the palette")
            .rows()
            .iter()
            .map(|row| row.title.clone())
            .collect()
    })
}

fn rename_target(h: &mut PlexiUiHarness, pane: u64) -> Option<std::path::PathBuf> {
    h.with_app_mut(|app| explorer(app, pane).rename_target())
}

/// Cmd+P, the row menu and the Actions menu run one command id, traced
/// the same way, on the same selection.
#[test]
fn explorer_menu_and_palette_invoke_the_same_command_id() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, files, pane) = explorer_with(&mut h, &["alpha"]);
    let copied =
        |h: &mut PlexiUiHarness| h.with_app_mut(|app| explorer(app, pane).last_copied_path.take());
    let expected = Some(files[0].display().to_string());
    let logs = crate::testing::test_log::capture();
    let dispatched = |logs: &crate::testing::test_log::LogCapture| {
        logs.lines()
            .iter()
            .filter(|line| {
                line.contains("command: view dispatch id=explorer/copy-path")
                    && line.contains(&format!("pane={pane}"))
            })
            .count()
    };

    open_palette_with_query(&mut h, "copy path");
    press(&mut h, egui::Key::Enter);
    assert_eq!(copied(&mut h), expected, "Cmd+P");
    assert_eq!(dispatched(&logs), 1);

    ctrl_enter(&mut h);
    run_from_menu(&mut h, "explorer/copy-path");
    assert_eq!(copied(&mut h), expected, "the row menu");
    assert_eq!(dispatched(&logs), 2);

    click_actions_button(&mut h);
    run_from_menu(&mut h, "explorer/copy-path");
    assert_eq!(copied(&mut h), expected, "the Actions menu");
    assert_eq!(dispatched(&logs), 3);
    assert!(
        logs.lines()
            .iter()
            .any(|line| line.contains("actions_menu: run id=explorer/copy-path")),
        "a menu traces the command it invokes"
    );
}

/// The Actions button is there in an empty folder and lists every command;
/// those that need a selection are disabled with their reason. Ctrl+Enter
/// with nothing selected opens the same menu.
#[test]
fn actions_lists_its_commands_in_an_empty_folder() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, _files, pane) = explorer_with(&mut h, &[]);
    let mut palette_ids = all_ids(&mut h, pane);
    let mut expected = actions_order();
    palette_ids.sort();
    expected.sort();
    assert_eq!(
        palette_ids, expected,
        "the Actions menu lists every command"
    );
    let expected = actions_order();

    let logs = crate::testing::test_log::capture();
    click_actions_button(&mut h);
    assert_eq!(menu_ids(&mut h).as_ref(), Some(&expected));
    assert!(logs.lines().iter().any(|line| line
        .contains("actions_menu: opened view=file_browser")
        && line.contains("route=pointer")
        && line.contains("set=all")));
    assert_eq!(
        menu_reason(&mut h, "explorer/move-to-trash"),
        Some("Select an item first")
    );
    assert_eq!(menu_reason(&mut h, "explorer/toggle-hidden"), None);
    press(&mut h, egui::Key::Escape);
    assert_eq!(menu_ids(&mut h), None);

    ctrl_enter(&mut h);
    assert_eq!(
        menu_ids(&mut h).as_ref(),
        Some(&expected),
        "Ctrl+Enter in an empty folder opens the Actions menu"
    );
}

/// The row menu (Ctrl+Enter or right-click on a row) lists the commands
/// that act on the selection and the Sort choices; the Actions button and
/// Cmd+P keep the other folder-level ones.
#[test]
fn row_menu_lists_only_selection_commands() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, _file, pane) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(pane).unwrap();
    h.run_steps(2);
    // The selection's commands, then the Sort choices at the bottom.
    let row: Vec<String> = ROW_MENU
        .iter()
        .chain(ROW_MENU_FOLDER)
        .chain(SORTS)
        .map(|id| id.to_string())
        .collect();

    ctrl_enter(&mut h);
    assert_eq!(menu_ids(&mut h), Some(row.clone()));
    press(&mut h, egui::Key::Escape);
    let at = selected_row_center(&mut h, pane);
    right_click(&mut h, at);
    assert_eq!(menu_ids(&mut h), Some(row));
    press(&mut h, egui::Key::Escape);

    click_actions_button(&mut h);
    let actions = menu_ids(&mut h).expect("the Actions menu");
    for id in ROW_MENU
        .iter()
        .chain(FOLDER_ONLY)
        .chain(ROW_MENU_FOLDER)
        .chain(SORTS)
    {
        assert!(actions.iter().any(|listed| listed == id), "{id} missing");
    }
    let (mut listed, mut palette) = (actions, all_ids(&mut h, pane));
    listed.sort();
    palette.sort();
    assert_eq!(listed, palette, "Actions lists what Cmd+P lists");
}

/// Right-click on an unselected row targets that row; on a row of the
/// multi-selection it keeps the multi-selection, and the command acts on
/// all of it.
#[test]
fn right_click_targets_its_row_or_keeps_the_selection() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, files, pane) = explorer_with(&mut h, &["alpha", "bravo", "charlie"]);
    let copied =
        |h: &mut PlexiUiHarness| h.with_app_mut(|app| explorer(app, pane).last_copied_path.take());
    press(&mut h, egui::Key::ArrowDown);
    press(&mut h, egui::Key::ArrowDown);
    let charlie_row = selected_row_center(&mut h, pane);
    press(&mut h, egui::Key::ArrowUp);
    press(&mut h, egui::Key::ArrowUp);
    assert_eq!(selection(&mut h, pane), vec![files[0].clone()]);

    right_click(&mut h, charlie_row);
    assert_eq!(selection(&mut h, pane), vec![files[2].clone()]);
    run_from_menu(&mut h, "explorer/copy-path");
    assert_eq!(copied(&mut h), Some(files[2].display().to_string()));

    select_all(&mut h);
    right_click(&mut h, charlie_row);
    assert_eq!(selection(&mut h, pane), files, "the selection is kept");
    run_from_menu(&mut h, "explorer/copy-path");
    let all = files
        .iter()
        .map(|file| file.display().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(copied(&mut h), Some(all));
}

/// Real keys: select a row, Ctrl+Enter, Down, Enter runs the highlighted
/// entry's command id on the selection; with several rows selected the
/// command acts on all of them.
#[test]
fn ctrl_enter_down_enter_runs_the_entry_on_the_selection() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, files, pane) = explorer_with(&mut h, &["alpha", "bravo", "charlie"]);
    press(&mut h, egui::Key::ArrowDown);
    assert_eq!(selection(&mut h, pane), vec![files[1].clone()]);
    let logs = crate::testing::test_log::capture();
    ctrl_enter(&mut h);
    assert_eq!(cursor_id(&mut h).as_deref(), Some("explorer/copy"));
    press(&mut h, egui::Key::ArrowDown);
    assert_eq!(cursor_id(&mut h).as_deref(), Some("explorer/cut"));
    press(&mut h, egui::Key::Enter);
    assert!(logs
        .lines()
        .iter()
        .any(|line| line.contains("command: view dispatch id=explorer/cut")));
    assert_eq!(
        h.with_app_mut(|app| explorer(app, pane).staged_paths()),
        Some(vec![files[1].clone()])
    );

    select_all(&mut h);
    ctrl_enter(&mut h);
    press(&mut h, egui::Key::ArrowDown);
    press(&mut h, egui::Key::ArrowDown);
    assert_eq!(cursor_id(&mut h).as_deref(), Some("explorer/copy-path"));
    press(&mut h, egui::Key::Enter);
    let all = files
        .iter()
        .map(|file| file.display().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        h.with_app_mut(|app| explorer(app, pane).last_copied_path.clone()),
        Some(all)
    );
    assert_eq!(
        selection(&mut h, pane),
        files,
        "running keeps the selection"
    );
}

// ── Move to Trash ──────────────────────────────────────────────────────────

/// Move to Trash in the row menu and the Actions menu shows Cmd+Backspace
/// and opens the confirmation Cmd+Backspace opens, for one selected entry.
/// Esc and Cancel keep the file.
#[test]
fn menu_trash_single_selection_opens_the_key_confirmation() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, files, pane) = explorer_with(&mut h, &["alpha", "bravo"]);
    let pending =
        |h: &mut PlexiUiHarness| h.with_app_mut(|app| explorer(app, pane).pending_trash_paths());
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Backspace);
    h.run_steps(3);
    let by_key = pending(&mut h);
    assert_eq!(by_key, Some(vec![files[0].clone()]));
    press(&mut h, egui::Key::Escape);
    assert_eq!(pending(&mut h), None);

    let chord =
        crate::ui::shortcuts::egui_chord_label((egui::Modifiers::COMMAND, egui::Key::Backspace));
    for (open_menu, cancel_by_button) in [
        (ctrl_enter as fn(&mut PlexiUiHarness), false),
        (click_actions_button, true),
    ] {
        open_menu(&mut h);
        let shown = h.with_app(|app| {
            app.actions_menu
                .as_ref()
                .and_then(|menu| {
                    menu.entries
                        .iter()
                        .find(|entry| entry.command_id == "explorer/move-to-trash")
                })
                .and_then(|entry| entry.chord.clone())
        });
        assert_eq!(shown.as_deref(), Some(chord.as_str()), "the row shows ⌘⌫");
        run_from_menu(&mut h, "explorer/move-to-trash");
        assert_eq!(pending(&mut h), by_key, "the same confirmation as the key");
        assert!(h.harness().query_by_label("Cancel").is_some());
        if cancel_by_button {
            h.harness().get_by_label("Cancel").click();
            h.run_steps(3);
        } else {
            press(&mut h, egui::Key::Escape);
        }
        assert_eq!(pending(&mut h), None);
        assert!(files.iter().all(|file| file.exists()), "the files stay");
    }
}

/// With several rows selected, the menu's Move to Trash confirms all of
/// them; Esc keeps them all.
#[test]
fn menu_trash_multi_selection_confirms_every_selected_entry() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, files, pane) = explorer_with(&mut h, &["alpha", "bravo", "charlie"]);
    select_all(&mut h);
    ctrl_enter(&mut h);
    run_from_menu(&mut h, "explorer/move-to-trash");
    assert_eq!(
        h.with_app_mut(|app| explorer(app, pane).pending_trash_paths()),
        Some(files.clone())
    );
    assert!(h
        .harness()
        .query_by_label("Move 3 selected items to the Trash?")
        .is_some());
    press(&mut h, egui::Key::Escape);
    assert!(files.iter().all(|file| file.exists()));
}

/// Right-click on an unselected row and Move to Trash confirms that row
/// alone.
#[test]
fn menu_trash_on_a_right_clicked_unselected_row_targets_that_row() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, files, pane) = explorer_with(&mut h, &["alpha", "bravo"]);
    press(&mut h, egui::Key::ArrowDown);
    let bravo_row = selected_row_center(&mut h, pane);
    press(&mut h, egui::Key::ArrowUp);
    right_click(&mut h, bravo_row);
    run_from_menu(&mut h, "explorer/move-to-trash");
    assert_eq!(
        h.with_app_mut(|app| explorer(app, pane).pending_trash_paths()),
        Some(vec![files[1].clone()])
    );
    h.harness().get_by_label("Cancel").click();
    h.run_steps(3);
    assert!(files.iter().all(|file| file.exists()));
}

/// In an empty folder Move to Trash is listed but disabled, and neither the
/// menu nor the key opens a confirmation.
#[test]
fn menu_trash_in_an_empty_folder_is_disabled() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, _files, pane) = explorer_with(&mut h, &[]);
    click_actions_button(&mut h);
    assert_eq!(
        menu_reason(&mut h, "explorer/move-to-trash"),
        Some("Select an item first")
    );
    press(&mut h, egui::Key::Escape);
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Backspace);
    h.run_steps(3);
    assert_eq!(
        h.with_app_mut(|app| explorer(app, pane).pending_trash_paths()),
        None
    );
}

/// Stint 1978: Cmd+Backspace opens the confirm, its Move to Trash button is
/// enabled at first draw, and a real Enter on the next frame trashes.
#[test]
fn cmd_backspace_then_enter_trashes_at_once() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, files, pane) = explorer_with(&mut h, &["alpha"]);
    let file = files[0].clone();
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Backspace);
    h.step();
    h.step();
    assert_eq!(
        h.with_app_mut(|app| explorer(app, pane).pending_trash_paths()),
        Some(files.clone())
    );
    assert!(file.exists(), "opening the confirm trashed the file");
    press(&mut h, egui::Key::Enter);
    assert!(!file.exists(), "a real Enter on the first frame trashes");
    #[cfg(target_os = "macos")]
    if let (Some(home), Some(name)) = (dirs::home_dir(), file.file_name()) {
        let _ = std::fs::remove_file(home.join(".Trash").join(name));
    }
}

/// Stint 1978: the Move to Trash button is drawn enabled on the confirm's
/// first frame.
#[test]
fn trash_confirm_button_is_enabled_at_first_draw() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, files, _pane) = explorer_with(&mut h, &["alpha"]);
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Backspace);
    h.step();
    h.step();
    let inactive = h.with_app(|app| {
        crate::ui::layout_report::snapshot(&app.ctx)
            .iter()
            .flat_map(|report| report.actions.iter())
            .find(|action| action.name == "Move to Trash")
            .expect("Move to Trash action drawn")
            .inactive
    });
    assert!(!inactive, "Move to Trash is greyed at first draw");
    h.save_screenshot(&evidence_png!()).expect("render failed");
    assert!(files[0].exists());
}

/// The Enter that runs Move to Trash from the menu never confirms the
/// dialog it opens, and the dialog still refuses a held or injected Enter;
/// a fresh, real Enter trashes.
#[test]
fn menu_trash_confirmation_keeps_the_destructive_input_guard() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, files, _pane) = explorer_with(&mut h, &["alpha"]);
    let file = files[0].clone();
    ctrl_enter(&mut h);
    run_from_menu(&mut h, "explorer/move-to-trash");
    h.run_steps(3);
    assert!(file.exists(), "the menu's Enter confirmed the dialog");
    assert!(h.harness().query_by_label("Cancel").is_some());

    injected(&mut h, key_tap(egui::Key::Enter));
    assert!(file.exists(), "an injected Enter trashed the file");
    assert!(h.harness().query_by_label("Cancel").is_some());
    press(&mut h, egui::Key::Enter);
    assert!(!file.exists(), "a fresh real Enter trashes the file");
    #[cfg(target_os = "macos")]
    if let (Some(home), Some(name)) = (dirs::home_dir(), file.file_name()) {
        let _ = std::fs::remove_file(home.join(".Trash").join(name));
    }
}

// ── Rename ─────────────────────────────────────────────────────────────────

/// Rename from Cmd+P and from the row menu opens the dialog F2 opens, on
/// the Explorer captured when the palette opened, not the focused one.
#[test]
fn rename_from_the_palette_and_the_row_menu_opens_the_f2_dialog() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_a_dir, a_file, a) = open_explorer(&mut h, "alpha.txt");
    let (_b_dir, _b_file, b) = open_explorer(&mut h, "bravo.txt");
    h.focus_pane(a).unwrap();
    h.run_steps(2);

    h.harness().key_press(egui::Key::F2);
    h.run_steps(3);
    let by_f2 = rename_target(&mut h, a);
    assert_eq!(by_f2, Some(a_file.clone()));
    press(&mut h, egui::Key::Escape);
    assert_eq!(rename_target(&mut h, a), None);

    open_palette_with_query(&mut h, "rename file");
    assert_eq!(
        h.with_app(|app| app.palette_selected_key()).as_deref(),
        Some("commands:explorer/rename")
    );
    let logs = crate::testing::test_log::capture();
    press(&mut h, egui::Key::Enter);
    assert_eq!(rename_target(&mut h, a), by_f2, "Cmd+P opens F2's dialog");
    assert_eq!(rename_target(&mut h, b), None, "only the invoking Explorer");
    assert!(logs.lines().iter().any(|line| line
        .contains("command: view dispatch id=explorer/rename")
        && line.contains(&format!("pane={a}"))));
    press(&mut h, egui::Key::Escape);
    assert_eq!(rename_target(&mut h, a), None);

    ctrl_enter(&mut h);
    let label = h.with_app(|app| {
        let menu = app.actions_menu.as_ref()?;
        menu.entries
            .iter()
            .find(|entry| entry.command_id == "explorer/rename")
            .map(|entry| (entry.title.clone(), entry.chord.clone()))
    });
    assert_eq!(
        label,
        Some((
            "Rename".to_string(),
            Some(crate::ui::shortcuts::egui_chord_label((
                egui::Modifiers::NONE,
                egui::Key::F2
            )))
        )),
        "the menu reads Rename with F2"
    );
    run_from_menu(&mut h, "explorer/rename");
    assert_eq!(
        rename_target(&mut h, a),
        by_f2,
        "the row menu opens F2's dialog"
    );
    assert!(h.harness().query_by_label("Cancel").is_some());
}

/// With two items selected Rename is listed, unavailable with its reason,
/// in Cmd+P and the row menu.
#[test]
fn rename_with_two_selected_is_unavailable_with_its_reason() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, _files, pane) = explorer_with(&mut h, &["alpha", "bravo"]);
    select_all(&mut h);
    ctrl_enter(&mut h);
    assert_eq!(
        menu_reason(&mut h, "explorer/rename"),
        Some("Select one item to rename")
    );
    press(&mut h, egui::Key::Escape);

    open_palette_with_query(&mut h, "rename file");
    let row = h.with_app(|app| {
        app.host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .unwrap()
            .rows()
            .iter()
            .find(|row| row.key.as_str() == "commands:explorer/rename")
            .map(|row| (row.title.clone(), row.unavailable.clone()))
    });
    assert_eq!(
        row,
        Some((
            "Rename file".to_string(),
            Some("Select one item to rename".into())
        ))
    );
    press(&mut h, egui::Key::Enter);
    assert_eq!(rename_target(&mut h, pane), None);
}

/// `rename` in Cmd+P from an Explorer lists Rename file, Rename pane and
/// Rename context in that order; from a terminal only the last two.
/// `rename folder` finds Rename file.
#[test]
fn rename_in_the_palette_lists_rename_file_first_from_an_explorer() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let terminal = add_terminal(&mut h, PLAIN);
    let (_dir, _file, pane) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(pane).unwrap();
    h.run_steps(2);

    open_palette_with_query(&mut h, "rename");
    assert_eq!(
        palette_titles(&mut h),
        ["Rename file", "Rename pane", "Rename context"]
    );
    h.save_screenshot(&evidence_png!()).expect("render failed");
    press(&mut h, egui::Key::Escape);

    open_palette_with_query(&mut h, "rename folder");
    assert_eq!(
        palette_titles(&mut h).first().map(String::as_str),
        Some("Rename file")
    );
    press(&mut h, egui::Key::Escape);

    h.focus_pane(terminal).unwrap();
    h.run_steps(2);
    open_palette_with_query(&mut h, "rename");
    assert_eq!(palette_titles(&mut h), ["Rename pane", "Rename context"]);
}

// ── Screenshots ────────────────────────────────────────────────────────────

/// Visual review: the Actions menu (empty folder) and the row menu, wide
/// and narrow.
#[test]
fn screenshot_explorer_actions_and_row_menus() {
    for (width, suffix) in [(1168.0, "normal"), (520.0, "narrow")] {
        let mut h = PlexiUiHarness::new_sized(width, 720.0);
        let (_dir, _files, _pane) = explorer_with(&mut h, &[]);
        assert!(h.harness().query_by_label("Actions \u{2304}").is_some());
        click_actions_button(&mut h);
        assert!(h.harness().query_by_label("Sort by").is_some());
        h.save_screenshot(&evidence_png!(format!("_actions_{suffix}")))
            .expect("render failed");

        let mut h = PlexiUiHarness::new_sized(width, 720.0);
        let (_dir, _files, pane) = explorer_with(&mut h, &["alpha", "bravo", "charlie"]);
        let at = selected_row_center(&mut h, pane);
        right_click(&mut h, at);
        assert!(h.harness().query_by_label("Move to Trash").is_some());
        assert!(h.harness().query_by_label("Sort by").is_some());
        h.save_screenshot(&evidence_png!(format!("_row_{suffix}")))
            .expect("render failed");
    }
}

fn explorer_cwd(h: &mut PlexiUiHarness, pane: u64) -> std::path::PathBuf {
    h.with_app_mut(|app| explorer(app, pane).cwd.clone())
}

fn ctrl_chord(h: &mut PlexiUiHarness, key: egui::Key) {
    h.harness().key_press_modifiers(egui::Modifiers::CTRL, key);
    h.run_steps(3);
}

fn command_traces(logs: &crate::testing::test_log::LogCapture, id: &str) -> usize {
    let needle = format!("file_browser: command {id} ");
    logs.lines()
        .iter()
        .filter(|line| line.contains(&needle))
        .count()
}

/// Stint 1939: Ctrl+D duplicates through the same command id as the row
/// menu, and writes the copy beside the source without touching it.
#[test]
fn ctrl_d_and_the_menu_run_the_duplicate_command() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (dir, files, pane) = explorer_with(&mut h, &["alpha"]);
    let logs = crate::testing::test_log::capture();
    let stem = files[0].file_stem().unwrap().to_string_lossy().into_owned();
    let first = dir.path().join(format!("{stem} copy.txt"));
    let second = dir.path().join(format!("{stem} copy copy.txt"));

    ctrl_chord(&mut h, egui::Key::D);
    assert!(first.exists(), "Ctrl+D wrote the copy");
    assert_eq!(command_traces(&logs, "explorer/duplicate"), 1);
    assert_eq!(
        selection(&mut h, pane),
        vec![first.clone()],
        "the copy is selected"
    );

    ctrl_enter(&mut h);
    run_from_menu(&mut h, "explorer/duplicate");
    assert!(second.exists(), "the menu entry wrote the next copy");
    assert_eq!(command_traces(&logs, "explorer/duplicate"), 2);
    assert!(files[0].exists() && first.exists(), "nothing was replaced");
}

/// Ctrl+[ and Ctrl+] run the Back and Forward command ids; the menu entries
/// say why they are unavailable when there is nowhere to go.
#[test]
fn ctrl_brackets_and_the_menu_run_back_and_forward() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (dir, _files, pane) = explorer_with(&mut h, &["alpha"]);
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).expect("mkdir");
    let logs = crate::testing::test_log::capture();

    click_actions_button(&mut h);
    assert_eq!(
        menu_reason(&mut h, "explorer/back"),
        Some("No earlier folder")
    );
    assert_eq!(
        menu_reason(&mut h, "explorer/forward"),
        Some("No later folder")
    );
    press(&mut h, egui::Key::Escape);

    h.with_app_mut(|app| explorer(app, pane).sync_cwd(sub.clone()));
    h.run_steps(2);
    ctrl_chord(&mut h, egui::Key::OpenBracket);
    assert_eq!(explorer_cwd(&mut h, pane), dir.path());
    assert_eq!(command_traces(&logs, "explorer/back"), 1);
    ctrl_chord(&mut h, egui::Key::CloseBracket);
    assert_eq!(explorer_cwd(&mut h, pane), sub);
    assert_eq!(command_traces(&logs, "explorer/forward"), 1);

    click_actions_button(&mut h);
    run_from_menu(&mut h, "explorer/back");
    assert_eq!(explorer_cwd(&mut h, pane), dir.path());
    assert_eq!(command_traces(&logs, "explorer/back"), 2);
    click_actions_button(&mut h);
    run_from_menu(&mut h, "explorer/forward");
    assert_eq!(explorer_cwd(&mut h, pane), sub);
    assert_eq!(command_traces(&logs, "explorer/forward"), 2);
}

/// Typing a search query is text editing: Ctrl+D and Ctrl+[ do nothing.
#[test]
fn ctrl_chords_do_nothing_while_searching() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (dir, files, pane) = explorer_with(&mut h, &["alpha"]);
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).expect("mkdir");
    h.with_app_mut(|app| explorer(app, pane).sync_cwd(sub.clone()));
    h.run_steps(2);
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
    h.run_steps(3);
    let logs = crate::testing::test_log::capture();

    ctrl_chord(&mut h, egui::Key::D);
    ctrl_chord(&mut h, egui::Key::OpenBracket);

    assert_eq!(explorer_cwd(&mut h, pane), sub);
    assert_eq!(command_traces(&logs, "explorer/duplicate"), 0);
    assert_eq!(command_traces(&logs, "explorer/back"), 0);
    assert!(files[0].exists());
}

/// Visual review (stint 1939): the toolbar's Back and Forward arrows disabled,
/// with Back available, and with both, and the menus with their Ctrl chords.
#[test]
fn screenshot_back_forward_arrows_and_menus() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (dir, _files, pane) = explorer_with(&mut h, &["alpha", "bravo"]);
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).expect("mkdir");
    h.save_screenshot(&evidence_png!("_1_no_history"))
        .expect("render failed");

    h.with_app_mut(|app| explorer(app, pane).sync_cwd(sub.clone()));
    h.run_steps(2);
    h.save_screenshot(&evidence_png!("_2_back_only"))
        .expect("render failed");

    ctrl_chord(&mut h, egui::Key::OpenBracket);
    h.save_screenshot(&evidence_png!("_3_forward_only"))
        .expect("render failed");

    click_actions_button(&mut h);
    h.save_screenshot(&evidence_png!("_4_actions_menu"))
        .expect("render failed");
    press(&mut h, egui::Key::Escape);

    ctrl_enter(&mut h);
    h.save_screenshot(&evidence_png!("_5_row_menu"))
        .expect("render failed");
}
