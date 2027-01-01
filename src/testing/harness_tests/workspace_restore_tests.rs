//! A session saved and reopened is the same session.

use super::*;
use crate::app::PlexiApp;
use egui::{Event, Key, Modifiers, RawInput};
use egui_tiles::Tile;

/// Everything a user would recognise: pages, their split trees, and what each
/// pane is and where.
fn shape(app: &PlexiApp) -> Vec<(u64, String, serde_json::Value, Option<u64>)> {
    app.windows
        .iter()
        .map(|window| {
            let mut panes: Vec<_> = window
                .panes
                .iter()
                .map(|(id, pane)| {
                    // A shell may spell its folder differently once it starts.
                    let cwd = pane.cwd();
                    let cwd = cwd.map(|cwd| crate::platform::path::canonical_or_self(&cwd));
                    (*id, cwd, pane.name.clone())
                })
                .collect();
            panes.sort();
            let focused = window.focused_pane.and_then(|tile| {
                match window.tree.tiles.get(tile) {
                    Some(Tile::Pane(id)) => Some(*id),
                    _ => None,
                }
            });
            (
                window.context_id,
                format!("{panes:?}"),
                serde_json::to_value(&window.tree).unwrap(),
                focused,
            )
        })
        .collect()
}

fn type_text(h: &mut HostHarness, text: &str) {
    h.frame(RawInput {
        events: vec![Event::Text(text.into())],
        ..Default::default()
    });
}

fn saved_file(h: &HostHarness) -> std::path::PathBuf {
    crate::workspace::workspace_path_in(h.profile_dir())
}

/// Two contexts, splits both ways and a tab, in folders of their own.
fn busy_session() -> (HostHarness, tempfile::TempDir) {
    let folders = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    h.add_focused_terminal();
    h.run_frames(2);
    h.app.split_focused(false).expect("split beside");
    h.app.split_focused(true).expect("split below");
    h.run_frames(2);
    h.press_key(Key::T, Modifiers::COMMAND);
    let root = folders.path().canonicalize().unwrap();
    h.app.new_context_at_path(root);
    h.run_frames(2);
    if h.app.active_focused_pane_id().is_none() {
        h.press_key(Key::T, Modifiers::COMMAND);
    }
    h.app.split_focused(false).expect("split the second context");
    h.run_frames(2);
    (h, folders)
}

#[test]
fn splits_tabs_contexts_folders_and_focus_come_back() {
    let (mut h, _folders) = busy_session();
    assert_eq!(h.app.router.iter().count(), 2);
    assert!(h.app.save_workspace_now());
    let before = shape(&h.app);
    assert!(before.len() >= 2, "{before:?}");

    let reopened = HostHarness::from_profile_dir(h.profile_dir());
    assert_eq!(shape(&reopened.app), before);
    assert_eq!(
        reopened.app.router.active().context_id,
        h.app.router.active().context_id
    );
}

#[test]
fn a_pane_opened_after_a_restart_never_reuses_an_id() {
    let (mut h, _folders) = busy_session();
    assert!(h.app.save_workspace_now());
    let mut reopened = HostHarness::from_profile_dir(h.profile_dir());
    let taken: std::collections::HashSet<u64> = reopened
        .app
        .windows
        .iter()
        .flat_map(|window| window.panes.keys().copied())
        .collect();
    let new = reopened.app.split_focused(false).expect("split");
    assert!(!taken.contains(&new), "{new} in {taken:?}");
}

/// Plexi beta refused 89 saves over this, and everything done after the first
/// of them was lost at the next quit.
#[test]
fn a_broken_layout_still_saves_every_pane() {
    let (mut h, _folders) = busy_session();
    let window = h.app.active_window;
    let panes: std::collections::BTreeSet<u64> =
        h.app.windows[window].panes.keys().copied().collect();
    assert!(panes.len() >= 2);
    // One pane loses its tile; the container still lists it.
    let lost = *panes.first().unwrap();
    let tree = &mut h.app.windows[window].tree;
    let tile = tree.tiles.find_pane(&lost).unwrap();
    tree.tiles.remove(tile);

    h.app.save_workspace_result().expect("the save goes through");

    let reopened = HostHarness::from_profile_dir(h.profile_dir());
    let back = &reopened.app.windows[window];
    assert_eq!(
        back.panes.keys().copied().collect::<std::collections::BTreeSet<_>>(),
        panes
    );
    for pane in &panes {
        assert!(back.tree.tiles.find_pane(pane).is_some(), "pane {pane} shows");
    }
}

#[test]
fn a_folder_deleted_since_does_not_stop_the_restore() {
    let (mut h, folders) = busy_session();
    assert!(h.app.save_workspace_now());
    let panes = h.pane_count();
    drop(folders);
    let reopened = HostHarness::from_profile_dir(h.profile_dir());
    assert!(reopened.app.workspace_load_failure.is_none());
    assert_eq!(reopened.pane_count(), panes);
}

#[test]
fn a_damaged_file_is_reported_and_never_saved_over() {
    let h = HostHarness::new();
    let file = saved_file(&h);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"{ not a workspace").unwrap();

    let mut reopened = HostHarness::from_profile_dir(h.profile_dir());
    reopened.add_focused_terminal();
    assert!(reopened.app.workspace_load_failure.is_some());
    assert!(!reopened.app.save_workspace_now());
    assert_eq!(std::fs::read(&file).unwrap(), b"{ not a workspace");
}

/// A workspace full Plexi saved, with a portal and an app pane in it.
#[test]
fn a_workspace_from_full_plexi_opens_and_its_original_is_kept() {
    let (mut h, _folders) = busy_session();
    assert!(h.app.save_workspace_now());
    let file = saved_file(&h);
    let mut old: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    old["version"] = 3.into();
    let panes = old["windows"][0]["panes"].as_array_mut().unwrap();
    assert!(panes.len() >= 2);
    panes[0]["kind"] = serde_json::json!("app");
    let original = serde_json::to_vec(&old).unwrap();
    std::fs::write(&file, &original).unwrap();

    let total = h.pane_count();
    let mut reopened = HostHarness::from_profile_dir(h.profile_dir());
    assert_eq!(reopened.pane_count(), total, "the app pane is a terminal now");
    assert!(reopened.app.save_workspace_now());
    let kept = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .filter_map(|entry| std::fs::read(entry.unwrap().path()).ok())
        .any(|bytes| bytes == original);
    assert!(kept, "the file full Plexi wrote is still beside the new one");
}

#[test]
fn zoom_fills_the_page_and_gives_the_split_back() {
    let (mut h, _folders) = busy_session();
    let window = h.app.active_window;
    let tree = serde_json::to_value(&h.app.windows[window].tree).unwrap();
    let chord = Modifiers::COMMAND | Modifiers::SHIFT;
    h.press_key(Key::Enter, chord);
    assert!(h.app.windows[window].zoomed_pane.is_some());
    assert!(h.app.save_workspace_now(), "zoomed sessions save too");
    h.press_key(Key::Enter, chord);
    assert!(h.app.windows[window].zoomed_pane.is_none());
    assert_eq!(serde_json::to_value(&h.app.windows[window].tree).unwrap(), tree);
}

#[test]
fn the_palette_runs_what_was_typed_and_keeps_keys_from_the_shell() {
    let (mut h, _folders) = busy_session();
    let panes = h.pane_count();
    h.press_key(Key::P, Modifiers::COMMAND);
    assert!(h.app.palette.is_some());
    type_text(&mut h, "zoom");
    h.run_frames(1);
    assert!(h.app.palette.is_some(), "typing goes to the palette");
    h.press_key(Key::Enter, Modifiers::NONE);
    h.run_frames(1);
    assert!(h.app.palette.is_none());
    assert!(h.app.windows[h.app.active_window].zoomed_pane.is_some());
    assert_eq!(h.pane_count(), panes);

    h.press_key(Key::P, Modifiers::COMMAND);
    h.press_key(Key::Escape, Modifiers::NONE);
    assert!(h.app.palette.is_none(), "Escape closes it");
}
