//! Stint 1394: the Explorer's commands that need typed input (New File, New
//! Folder, Go to Folder) collect it in the palette's inline fields (stint
//! 1393). Cmd+P and the Explorer's menus lead to the same form for the same
//! command id; a refused value stays in the form with the reason, and Esc
//! creates nothing. The Explorer's own slash bar is gone.

use super::explorer_menus::{click_actions_button, run_from_menu};
use super::view_commands::{explorer, open_palette_with_query};
use super::*;
use crate::app::view_trait::View;
use plexi_host_model::picker::PickerId;

/// A folder tree `root/nested/{a.txt, deeper/}` and an Explorer on `at`,
/// focused.
fn explorer_in_tree(
    h: &mut PlexiUiHarness,
    at: &str,
) -> (tempfile::TempDir, std::path::PathBuf, u64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical tempdir");
    let nested = root.join("nested");
    std::fs::create_dir_all(nested.join("deeper")).expect("fixture folders");
    std::fs::write(nested.join("a.txt"), b"a").expect("fixture file");
    h.with_app_mut(|app| app.set_context_root(root.clone(), None));
    let before: Vec<u64> = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .keys()
            .copied()
            .collect()
    });
    h.open_file_browser(root.join(at));
    h.run_steps(3);
    let pane = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .keys()
            .copied()
            .find(|id| !before.contains(id))
            .expect("the new Explorer pane")
    });
    h.focus_pane(pane).unwrap();
    h.run_steps(2);
    settle(h, pane);
    (dir, root, pane)
}

fn settle(h: &mut PlexiUiHarness, pane: u64) {
    h.with_app_mut(|app| explorer(app, pane).settle());
    h.run_steps(2);
}

/// Type `text` into whatever text field has focus, as real text input.
fn type_text(h: &mut PlexiUiHarness, text: &str) {
    for ch in text.chars() {
        h.harness()
            .input_mut()
            .events
            .push(egui::Event::Text(ch.to_string()));
        h.step();
    }
    h.run_steps(2);
}

fn press(h: &mut PlexiUiHarness, key: egui::Key) {
    h.harness().key_press(key);
    h.run_steps(3);
}

fn palette_open(h: &mut PlexiUiHarness) -> bool {
    h.with_app(|app| app.command_palette_open())
}

/// The open form's values, or `None` when no form is open.
fn form_values(h: &mut PlexiUiHarness) -> Option<Vec<String>> {
    h.with_app(|app| {
        let form = app.host.picker(PickerId::Palette)?.form()?;
        Some(form.values().to_vec())
    })
}

fn shown(h: &mut PlexiUiHarness, text: &str) -> bool {
    h.harness().query_by_label_contains(text).is_some()
}

fn folder(h: &mut PlexiUiHarness, pane: u64) -> std::path::PathBuf {
    h.with_app_mut(|app| {
        let state = explorer(app, pane)
            .semantic_state()
            .expect("Explorer state");
        std::path::PathBuf::from(state["folder"].as_str().expect("folder"))
    })
}

fn selection(h: &mut PlexiUiHarness, pane: u64) -> Vec<std::path::PathBuf> {
    h.with_app_mut(|app| explorer(app, pane).selected_paths())
}

/// Cmd+P, the command's title, Enter: the form of `id` is open.
fn open_form(h: &mut PlexiUiHarness, query: &str, id: &str) {
    open_palette_with_query(h, query);
    assert_eq!(
        h.with_app(|app| app.palette_selected_key()).as_deref(),
        Some(format!("commands:{id}").as_str()),
        "Cmd+P lists {id} for `{query}`"
    );
    press(h, egui::Key::Enter);
    assert_eq!(
        form_values(h),
        Some(vec![String::new()]),
        "Enter on {id} opens its one empty field"
    );
}

/// Walkthrough step 6: in a nested folder, Cmd+P, New File, `t.md`, Return.
/// The file exists, is selected once the relisting lands, and opens in an
/// editor beside the Explorer.
#[test]
fn new_file_through_the_palette_creates_and_opens_it() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, pane) = explorer_in_tree(&mut h, "nested");
    let logs = crate::testing::test_log::capture();

    open_form(&mut h, "new file", "explorer/new-file");
    type_text(&mut h, "t.md");
    press(&mut h, egui::Key::Enter);

    let created = root.join("nested/t.md");
    assert!(
        created.is_file(),
        "t.md is created in the Explorer's folder"
    );
    assert!(!palette_open(&mut h), "a created file closes the palette");
    settle(&mut h, pane);
    assert_eq!(selection(&mut h, pane), vec![created.clone()]);
    let mut editor = None;
    for _ in 0..60 {
        editor = h.with_app(|app| app.find_open_text_editor_pane_any_window(&created));
        if editor.is_some() {
            break;
        }
        h.step();
    }
    let editor = editor.expect("t.md opens in an editor");
    assert_ne!(editor, pane, "the editor is beside the Explorer, not in it");
    assert!(
        h.with_app(|app| app.windows[app.active_window].panes.contains_key(&pane)),
        "the Explorer stays open"
    );
    assert!(logs.lines().iter().any(|line| line
        .contains("file_browser: command explorer/new-file")
        && line.contains("created")));
}

/// A name with no extension is a Markdown note (Ian's ruling).
#[test]
fn new_file_without_an_extension_is_markdown() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, _pane) = explorer_in_tree(&mut h, "nested");
    open_form(&mut h, "new file", "explorer/new-file");
    type_text(&mut h, "plan");
    press(&mut h, egui::Key::Enter);
    assert!(root.join("nested/plan.md").is_file());
    assert!(!root.join("nested/plan").exists());
}

/// Walkthrough finding F7: a taken name is reported in the form and nothing
/// is created, replaced or opened. Without an extension the `.md` name is
/// the one checked.
#[test]
fn new_file_with_a_taken_name_reports_a_collision() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, _pane) = explorer_in_tree(&mut h, "nested");
    let taken = root.join("nested/taken.md");
    std::fs::write(&taken, b"keep").expect("fixture");

    for typed in ["taken.md", "taken"] {
        open_form(&mut h, "new file", "explorer/new-file");
        type_text(&mut h, typed);
        press(&mut h, egui::Key::Enter);
        assert!(palette_open(&mut h), "`{typed}`: the form stays open");
        assert_eq!(
            form_values(&mut h),
            Some(vec![typed.to_string()]),
            "`{typed}`: the typed name is kept"
        );
        assert!(
            shown(&mut h, "taken.md already exists"),
            "`{typed}`: the collision is shown in the form"
        );
        assert_eq!(std::fs::read(&taken).expect("read"), b"keep");
        assert_eq!(
            h.with_app(|app| app.find_open_text_editor_pane_any_window(&taken)),
            None,
            "`{typed}`: the old file is not opened"
        );
        press(&mut h, egui::Key::Escape);
        press(&mut h, egui::Key::Escape);
        assert!(!palette_open(&mut h));
    }
}

/// Stint 2151: New File in a folder above the context root is refused in the
/// form with the root named, creates nothing, and opens nothing. The
/// screenshot shows the refusal.
#[test]
fn new_file_above_the_context_root_is_refused_with_the_root() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, _pane) = explorer_in_tree(&mut h, "");
    let context = root.join("nested");
    h.with_app_mut(|app| app.set_context_root(context.clone(), None));
    h.run_steps(3);
    open_form(&mut h, "new file", "explorer/new-file");
    type_text(&mut h, "stray.md");
    press(&mut h, egui::Key::Enter);
    assert!(palette_open(&mut h), "the form stays open");
    assert!(
        shown(&mut h, "stray.md would be outside this context"),
        "the refusal is shown in the form"
    );
    assert!(
        shown(&mut h, &context.display().to_string()),
        "the refusal names the root"
    );
    assert!(!root.join("stray.md").exists(), "nothing is created");
    h.save_screenshot(&evidence_png!("_outside_root_refused"))
        .expect("render the refusal");
}

/// Esc in the form steps back to the query; a second Esc closes the
/// palette. Nothing is created.
#[test]
fn escape_in_the_new_file_form_creates_nothing() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, _pane) = explorer_in_tree(&mut h, "nested");
    open_form(&mut h, "new file", "explorer/new-file");
    type_text(&mut h, "t.md");
    press(&mut h, egui::Key::Escape);
    assert!(palette_open(&mut h), "Esc steps back to the query");
    assert_eq!(form_values(&mut h), None);
    press(&mut h, egui::Key::Escape);
    assert!(!palette_open(&mut h));
    assert!(!root.join("nested/t.md").exists(), "Esc creates nothing");
}

/// New Folder: created in the Explorer's folder and selected, not entered;
/// a taken name is reported in the form.
#[test]
fn new_folder_through_the_palette_creates_and_selects_it() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, pane) = explorer_in_tree(&mut h, "nested");
    open_form(&mut h, "new folder", "explorer/new-folder");
    type_text(&mut h, "drafts");
    press(&mut h, egui::Key::Enter);
    let made = root.join("nested/drafts");
    assert!(made.is_dir());
    assert!(!palette_open(&mut h));
    settle(&mut h, pane);
    assert_eq!(folder(&mut h, pane), root.join("nested"), "not entered");
    assert_eq!(selection(&mut h, pane), vec![made]);

    open_form(&mut h, "new folder", "explorer/new-folder");
    type_text(&mut h, "deeper");
    press(&mut h, egui::Key::Enter);
    assert!(palette_open(&mut h), "a taken name keeps the form open");
    assert!(shown(&mut h, "deeper already exists"));
}

/// Go to Folder: Tab completes a folder name relative to the Explorer's
/// folder, Enter goes there, and Back returns.
#[test]
fn go_to_folder_completes_with_tab_and_back_returns() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, pane) = explorer_in_tree(&mut h, "");
    open_form(&mut h, "go to folder", "explorer/go-to-folder");
    type_text(&mut h, "nes");
    press(&mut h, egui::Key::Tab);
    assert_eq!(form_values(&mut h), Some(vec!["nested/".to_string()]));
    type_text(&mut h, "dee");
    press(&mut h, egui::Key::Tab);
    assert_eq!(
        form_values(&mut h),
        Some(vec!["nested/deeper/".to_string()])
    );
    press(&mut h, egui::Key::Enter);
    assert!(!palette_open(&mut h));
    settle(&mut h, pane);
    assert_eq!(folder(&mut h, pane), root.join("nested/deeper"));

    h.harness()
        .key_press_modifiers(egui::Modifiers::CTRL, egui::Key::OpenBracket);
    h.run_steps(3);
    settle(&mut h, pane);
    assert_eq!(folder(&mut h, pane), root, "Back returns");
}

/// A missing path, or a file, is reported in the form; the Explorer stays.
#[test]
fn go_to_folder_reports_a_missing_or_file_path() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, pane) = explorer_in_tree(&mut h, "nested");
    for (typed, reason) in [("nope", "No folder at"), ("a.txt", "is not a folder")] {
        open_form(&mut h, "go to folder", "explorer/go-to-folder");
        type_text(&mut h, typed);
        press(&mut h, egui::Key::Enter);
        assert!(palette_open(&mut h), "`{typed}`: the form stays open");
        assert!(shown(&mut h, reason), "`{typed}`: says `{reason}`");
        press(&mut h, egui::Key::Escape);
        press(&mut h, egui::Key::Escape);
    }
    assert_eq!(folder(&mut h, pane), root.join("nested"));
}

/// The Actions menu leads to the same form for the same command id as
/// Cmd+P; Esc there closes the form and creates nothing. Rename, New
/// Folder and Go to Folder are in both with the same ids.
#[test]
fn actions_menu_opens_the_same_form_with_the_same_command_id() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, pane) = explorer_in_tree(&mut h, "nested");
    h.with_app_mut(|app| {
        assert!(explorer(app, pane).select_entry_named_for_test("a.txt"));
    });

    click_actions_button(&mut h);
    let ids = super::actions_menu::menu_ids(&mut h).expect("the Actions menu");
    for id in [
        "explorer/new-file",
        "explorer/new-folder",
        "explorer/go-to-folder",
        "explorer/rename",
    ] {
        assert!(ids.iter().any(|listed| listed == id), "{id} in {ids:?}");
    }
    run_from_menu(&mut h, "explorer/new-folder");
    assert!(palette_open(&mut h), "the menu opens the palette's form");
    assert_eq!(
        h.with_app(|app| app.palette_selected_key()).as_deref(),
        Some("commands:explorer/new-folder")
    );
    assert_eq!(form_values(&mut h), Some(vec![String::new()]));
    type_text(&mut h, "from-menu");
    press(&mut h, egui::Key::Enter);
    assert!(root.join("nested/from-menu").is_dir());
    assert!(!palette_open(&mut h));

    click_actions_button(&mut h);
    run_from_menu(&mut h, "explorer/new-file");
    type_text(&mut h, "never.md");
    press(&mut h, egui::Key::Escape);
    assert!(!palette_open(&mut h), "Esc closes a form a menu opened");
    assert!(!root.join("nested/never.md").exists());

    for (query, id) in [
        ("rename file", "explorer/rename"),
        ("new folder", "explorer/new-folder"),
        ("go to folder", "explorer/go-to-folder"),
    ] {
        open_palette_with_query(&mut h, query);
        assert_eq!(
            h.with_app(|app| app.palette_selected_key()).as_deref(),
            Some(format!("commands:{id}").as_str())
        );
        press(&mut h, egui::Key::Escape);
    }
}

/// `/` no longer opens anything and starts no filter; inside a filter it
/// types like any other character.
#[test]
fn slash_in_the_explorer_starts_nothing() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, _root, pane) = explorer_in_tree(&mut h, "nested");
    let slash = |h: &mut PlexiUiHarness| {
        h.harness().key_press(egui::Key::Slash);
        h.harness()
            .input_mut()
            .events
            .push(egui::Event::Text("/".into()));
        h.run_steps(3);
    };
    let query = |h: &mut PlexiUiHarness| {
        h.with_app_mut(|app| {
            explorer(app, pane).semantic_state().expect("state")["search_query"].clone()
        })
    };
    slash(&mut h);
    assert_eq!(query(&mut h), serde_json::Value::Null, "no filter started");
    assert!(!palette_open(&mut h));
    assert!(!shown(&mut h, "ACTION"), "no action bar");

    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
    h.run_steps(2);
    type_text(&mut h, "a");
    slash(&mut h);
    assert_eq!(query(&mut h), serde_json::json!("a/"));
}

/// Visual review (stint 1394): the New File form, its collision, Go to
/// Folder mid-completion, and the Explorer footer with no "/ actions" hint.
#[test]
fn screenshot_explorer_palette_forms() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, root, _pane) = explorer_in_tree(&mut h, "nested");
    std::fs::write(root.join("nested/t.md"), b"keep").expect("fixture");

    assert!(h.host_has_label("open"), "the footer is drawn");
    assert!(
        !h.host_has_label("actions"),
        "the footer has no \"/ actions\" hint"
    );
    h.save_screenshot(&evidence_png!("_footer"))
        .expect("render the footer");

    open_form(&mut h, "new file", "explorer/new-file");
    h.save_screenshot(&evidence_png!("_new_file_form"))
        .expect("render the form");
    type_text(&mut h, "t.md");
    press(&mut h, egui::Key::Enter);
    assert!(shown(&mut h, "t.md already exists"));
    h.save_screenshot(&evidence_png!("_collision"))
        .expect("render the collision");
    press(&mut h, egui::Key::Escape);
    press(&mut h, egui::Key::Escape);

    open_form(&mut h, "go to folder", "explorer/go-to-folder");
    type_text(&mut h, "dee");
    press(&mut h, egui::Key::Tab);
    assert_eq!(form_values(&mut h), Some(vec!["deeper/".to_string()]));
    h.save_screenshot(&evidence_png!("_go_to_folder"))
        .expect("render Go to Folder");
}
