//! Stint 1934: Cmd+E opens one persistent Explorer as a right split, and Esc
//! steps back one layer at a time instead of closing it.

use super::FileBrowserView;
use crate::host::pane::ViewRuntime;
use crate::testing::HostHarness;
use egui::{Key, Modifiers, RawInput};
use egui_tiles::{Container, LinearDir, Tile};
use plexi_host_model::model::PaneId;
use std::path::{Path, PathBuf};

/// Every open Explorer pane.
fn explorer_panes(h: &HostHarness) -> Vec<PaneId> {
    let mut ids: Vec<_> = h
        .app
        .windows
        .iter()
        .flat_map(|w| w.panes.iter())
        .filter(|(_, pane)| {
            pane.as_view()
                .is_some_and(|v| v.manifest_id == "file_browser")
        })
        .map(|(id, _)| *id)
        .collect();
    ids.sort();
    ids
}

fn the_explorer(h: &HostHarness) -> PaneId {
    let ids = explorer_panes(h);
    assert_eq!(ids.len(), 1, "exactly one Explorer: {ids:?}");
    ids[0]
}

fn browser(h: &mut HostHarness, pane: PaneId) -> &mut FileBrowserView {
    let view = h
        .app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane))
        .and_then(|p| p.as_view_mut())
        .expect("Explorer pane");
    let ViewRuntime::Builtin(b) = &mut view.runtime else {
        panic!("Explorer is a builtin view");
    };
    b.as_any_mut()
        .downcast_mut::<FileBrowserView>()
        .expect("FileBrowserView")
}

/// The horizontal container holding `pane` and the index of `pane` in it.
fn horizontal_slot(h: &HostHarness, pane: PaneId) -> (egui_tiles::TileId, usize) {
    let tiles = &h.app.windows[0].tree.tiles;
    let mut tile = tiles.find_pane(&pane).expect("pane has a tile");
    let mut parent = tiles.parent_of(tile).expect("pane is inside a split");
    // A pane may sit in its own single-tab container inside the split.
    while let Some(Tile::Container(Container::Tabs(_))) = tiles.get(parent) {
        tile = parent;
        parent = tiles
            .parent_of(tile)
            .expect("tab container is inside a split");
    }
    let Some(Tile::Container(Container::Linear(linear))) = tiles.get(parent) else {
        panic!("pane {pane} is not in a linear split");
    };
    assert_eq!(linear.dir, LinearDir::Horizontal, "a side-by-side split");
    let index = linear
        .children
        .iter()
        .position(|child| *child == tile)
        .expect("child of its parent");
    (parent, index)
}

/// Press and release `key`, as a person does: a second press of a key never
/// released is a repeat.
fn tap(h: &mut HostHarness, key: Key, modifiers: Modifiers) {
    h.press_key(key, modifiers);
    h.frame(RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events: vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers,
        }],
        ..Default::default()
    });
}

fn cmd_e(h: &mut HostHarness) {
    tap(h, Key::E, Modifiers::COMMAND);
    h.run_frames(1);
}

fn type_text(h: &mut HostHarness, text: &str) {
    h.frame(RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events: vec![egui::Event::Text(text.to_string())],
        ..Default::default()
    });
}

/// A harness whose workspace root holds `sub/{a,b,c}.txt`, `notes.md` and
/// `caller.txt`, with `caller.txt` open in a focused editor to press Cmd+E
/// from. (The harness's `add_test_pane` is itself a file browser runtime.)
fn workspace() -> (HostHarness, PaneId, PathBuf) {
    let mut h = HostHarness::new();
    let root = h.workspace_root().canonicalize().expect("canonical root");
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(root.join("sub").join(name), name).expect("write fixture");
    }
    std::fs::write(root.join("notes.md"), "# notes").expect("write notes");
    std::fs::write(root.join("caller.txt"), "caller").expect("write caller");
    h.app.set_context_root(root.clone(), None);
    h.app
        .open_text_editor_at_path(root.join("caller.txt"))
        .expect("caller editor");
    let caller = h
        .app
        .find_open_text_editor_pane_any_window(&root.join("caller.txt"))
        .expect("caller editor pane");
    h.focus_pane(caller);
    h.run_frames(1);
    (h, caller, root)
}

fn select(h: &mut HostHarness, pane: PaneId, name: &str) {
    let b = browser(h, pane);
    b.selected = b
        .entries
        .iter()
        .position(|e| e.name == name)
        .unwrap_or_else(|| panic!("{name} listed"));
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().expect("canonical")
}

#[test]
fn cmd_e_opens_a_right_split_and_a_second_press_focuses_it() {
    let (mut h, caller, root) = workspace();
    let panes_before = h.pane_count();

    cmd_e(&mut h);
    let explorer = the_explorer(&h);
    assert_ne!(
        explorer, caller,
        "the Explorer is a new pane, not an overlay"
    );
    assert_eq!(h.pane_count(), panes_before + 1);
    let (split, explorer_index) = horizontal_slot(&h, explorer);
    let (caller_split, caller_index) = horizontal_slot(&h, caller);
    assert_eq!(split, caller_split, "beside the invoking pane");
    assert_eq!(explorer_index, caller_index + 1, "to its right");
    assert_eq!(h.app.active_focused_pane_id(), Some(explorer));
    assert_eq!(canonical(&browser(&mut h, explorer).cwd), root);

    h.focus_pane(caller);
    h.run_frames(1);
    cmd_e(&mut h);
    assert_eq!(the_explorer(&h), explorer, "no second Explorer");
    assert_eq!(h.pane_count(), panes_before + 1);
    assert_eq!(h.app.active_focused_pane_id(), Some(explorer));

    // Pressed from the Explorer itself it stays open and focused.
    cmd_e(&mut h);
    assert_eq!(the_explorer(&h), explorer);
    assert_eq!(h.app.active_focused_pane_id(), Some(explorer));
}

#[test]
fn enter_on_a_file_opens_the_editor_beside_the_split_explorer() {
    let (mut h, _caller, root) = workspace();
    cmd_e(&mut h);
    let explorer = the_explorer(&h);
    select(&mut h, explorer, "notes.md");

    tap(&mut h, Key::Enter, Modifiers::NONE);
    h.app.wait_for_file_opens_for_test();
    h.run_frames(2);

    let editor = h
        .app
        .find_open_text_editor_pane_any_window(&root.join("notes.md"))
        .expect("notes.md opened in the editor");
    assert_eq!(the_explorer(&h), explorer, "the Explorer stays open");
    let (split, explorer_index) = horizontal_slot(&h, explorer);
    let (editor_split, editor_index) = horizontal_slot(&h, editor);
    assert_eq!(split, editor_split, "the editor opens beside the Explorer");
    assert_eq!(editor_index, explorer_index + 1, "to its right");
    let b = browser(&mut h, explorer);
    assert_eq!(canonical(&b.cwd), root, "the Explorer keeps its folder");
    assert_eq!(
        b.selected_entry().map(|e| e.name.as_str()),
        Some("notes.md"),
        "and its selection"
    );
}

#[test]
fn explorer_folder_is_restored_after_a_host_restart() {
    let (mut h, _caller, root) = workspace();
    let profile = h.profile_dir().to_path_buf();
    cmd_e(&mut h);
    let explorer = the_explorer(&h);
    select(&mut h, explorer, "sub");
    tap(&mut h, Key::Enter, Modifiers::NONE);
    h.run_frames(1);
    assert_eq!(canonical(&browser(&mut h, explorer).cwd), root.join("sub"));
    assert!(h.app.save_workspace_now(), "workspace must save");

    let mut restarted = HostHarness::from_profile_dir(&profile);
    restarted.run_frames(2);
    let restored = the_explorer(&restarted);
    assert_eq!(
        canonical(&browser(&mut restarted, restored).cwd),
        root.join("sub")
    );
}

#[test]
fn esc_clears_the_filter_then_the_selection_then_goes_up_one_folder() {
    let (mut h, _caller, root) = workspace();
    cmd_e(&mut h);
    let explorer = the_explorer(&h);
    select(&mut h, explorer, "sub");
    tap(&mut h, Key::Enter, Modifiers::NONE);
    tap(&mut h, Key::ArrowDown, Modifiers::SHIFT);
    tap(&mut h, Key::F, Modifiers::COMMAND);
    type_text(&mut h, "t");
    h.run_frames(1);
    {
        let b = browser(&mut h, explorer);
        assert_eq!(canonical(&b.cwd), root.join("sub"));
        assert_eq!(b.search_query, "t");
        assert_eq!(b.multi_selected.len(), 2, "setup: two rows selected");
    }

    tap(&mut h, Key::Escape, Modifiers::NONE);
    assert_eq!(the_explorer(&h), explorer, "open after the first Esc");
    {
        let b = browser(&mut h, explorer);
        assert!(
            !b.search_open() && b.search_query.is_empty(),
            "filter cleared"
        );
        assert_eq!(b.multi_selected.len(), 2, "selection kept");
        assert_eq!(canonical(&b.cwd), root.join("sub"));
    }

    tap(&mut h, Key::Escape, Modifiers::NONE);
    assert_eq!(the_explorer(&h), explorer, "open after the second Esc");
    {
        let b = browser(&mut h, explorer);
        assert!(b.multi_selected.is_empty(), "selection cleared");
        assert_eq!(canonical(&b.cwd), root.join("sub"));
    }

    tap(&mut h, Key::Escape, Modifiers::NONE);
    h.run_frames(1);
    assert_eq!(the_explorer(&h), explorer, "open after the third Esc");
    {
        let b = browser(&mut h, explorer);
        assert_eq!(canonical(&b.cwd), root, "up one folder");
        assert_eq!(
            b.selected_entry().map(|e| e.name.as_str()),
            Some("sub"),
            "the folder it came from stays selected"
        );
    }

    // Esc's step up goes through history like Left arrow: Back returns.
    tap(&mut h, Key::OpenBracket, Modifiers::CTRL);
    assert_eq!(canonical(&browser(&mut h, explorer).cwd), root.join("sub"));
}

#[test]
fn esc_at_the_top_folder_changes_nothing_and_closes_nothing() {
    let (mut h, _caller, _root) = workspace();
    cmd_e(&mut h);
    let explorer = the_explorer(&h);
    browser(&mut h, explorer).navigate_into(PathBuf::from("/"));
    h.run_frames(1);
    let panes = h.pane_count();

    tap(&mut h, Key::Escape, Modifiers::NONE);
    h.run_frames(1);
    assert_eq!(the_explorer(&h), explorer);
    assert_eq!(h.pane_count(), panes);
    let b = browser(&mut h, explorer);
    assert_eq!(b.cwd, PathBuf::from("/"));

    // Holding Esc sends repeats; they neither step back nor close the split.
    h.press_key(Key::Escape, Modifiers::NONE);
    h.press_key(Key::Escape, Modifiers::NONE);
    h.run_frames(1);
    assert_eq!(the_explorer(&h), explorer, "a held Esc never closes it");
    assert_eq!(h.pane_count(), panes);
}

#[test]
fn backspace_with_an_empty_filter_does_not_change_folder() {
    let (mut h, _caller, root) = workspace();
    cmd_e(&mut h);
    let explorer = the_explorer(&h);
    select(&mut h, explorer, "sub");
    tap(&mut h, Key::Enter, Modifiers::NONE);

    tap(&mut h, Key::Backspace, Modifiers::NONE);
    h.run_frames(1);
    let b = browser(&mut h, explorer);
    assert_eq!(canonical(&b.cwd), root.join("sub"));
    assert!(!b.search_open());
}

#[test]
fn footer_hint_reads_esc_back() {
    assert!(super::BROWSING_HINTS
        .iter()
        .any(|(action, label)| *action == super::FileBrowserAction::Escape && *label == "back"));
    assert!(super::BROWSING_HINTS
        .iter()
        .all(|(_, label)| *label != "close"));
}
