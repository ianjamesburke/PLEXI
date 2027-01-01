use super::*;

#[test]
fn split_vertical_adds_pane() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    h.focus_pane(pane_id);
    h.run_frames(1);

    assert_eq!(h.pane_count(), 1);
    h.app.split_focused(true);
    assert_eq!(
        h.pane_count(),
        2,
        "SplitVertical should add a terminal pane"
    );
}

#[test]
fn split_horizontal_adds_pane() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    h.focus_pane(pane_id);
    h.run_frames(1);

    assert_eq!(h.pane_count(), 1);
    h.app.split_focused(false);
    assert_eq!(
        h.pane_count(),
        2,
        "SplitHorizontal should add a terminal pane"
    );
}


#[test]
fn ordinary_splits_keep_nested_split_inside_selected_pane() {
    use egui_tiles::{Container, LinearDir, Tile};
    let mut h = HostHarness::new();
    let first = h.add_test_pane();
    h.focus_pane(first);
    h.run_frames(2);
    h.press_key(
        egui::Key::D,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    h.run_frames(2);
    let bottom = h
        .app
        .active_focused_pane_id()
        .expect("stacked pane focused");
    assert_ne!(bottom, first);
    h.press_key(egui::Key::D, egui::Modifiers::COMMAND);
    h.run_frames(2);
    let win = &h.app.windows[h.app.active_window];
    let root = win.tree.root().unwrap();
    let Some(Tile::Container(Container::Linear(rows))) = win.tree.tiles.get(root) else {
        panic!("expected stacked root");
    };
    assert_eq!(
        rows.dir,
        LinearDir::Vertical,
        "splitting bottom pane must preserve the top/bottom root"
    );
    assert_eq!(rows.children.len(), 2);
    let first_tile = win.find_first_pane_in(rows.children[0]).unwrap();
    assert!(matches!(win.tree.tiles.get(first_tile), Some(Tile::Pane(id)) if *id == first));
    let Some(Tile::Container(Container::Linear(bottom_pair))) =
        win.tree.tiles.get(rows.children[1])
    else {
        panic!("bottom pane must become a nested split");
    };
    assert_eq!(bottom_pair.dir, LinearDir::Horizontal);
    assert_eq!(bottom_pair.children.len(), 2);
}

#[test]
fn ordinary_splits_first_pair_has_equal_shares_after_frames() {
    use egui_tiles::{Container, Tile};
    let mut h = HostHarness::new();
    let first = h.add_test_pane();
    h.focus_pane(first);
    h.run_frames(2);
    h.press_key(egui::Key::D, egui::Modifiers::COMMAND);
    h.run_frames(4);
    let win = &h.app.windows[h.app.active_window];
    let Some(Tile::Container(Container::Linear(pair))) =
        win.tree.tiles.get(win.tree.root().unwrap())
    else {
        panic!("expected side-by-side split");
    };
    assert_eq!(pair.children.len(), 2);
    let widths = pair.shares.split(&pair.children, 1000.0);
    assert!(
        (widths[0] - widths[1]).abs() < 1.0,
        "ordinary first split must be equal: {widths:?}"
    );
}

#[test]
fn ordinary_splits_cmd_n_preserves_previous_window_and_returns_to_it() {
    let mut h = HostHarness::new();
    let first = h.add_test_pane();
    h.focus_pane(first);
    h.run_frames(2);
    h.press_key(egui::Key::D, egui::Modifiers::COMMAND);
    h.run_frames(3);
    let original = h.app.active_window;
    let tree = serde_json::to_value(&h.app.windows[original].tree).unwrap();
    let context = h.app.windows[original].context_id;
    h.press_key(egui::Key::N, egui::Modifiers::COMMAND);
    h.run_frames(3);
    assert_eq!(h.window_count(), 2);
    assert_ne!(h.app.active_window, original);
    let new_window = &h.app.windows[h.app.active_window];
    assert_eq!(new_window.context_id, context);
    assert_eq!(new_window.panes.len(), 1);
    let pane = h.app.active_focused_pane_id().unwrap();
    assert!(h.app.pane_qualifies_for_input(pane));
    assert_eq!(
        serde_json::to_value(&h.app.windows[original].tree).unwrap(),
        tree
    );
    h.press_key(egui::Key::H, egui::Modifiers::COMMAND);
    h.run_frames(2);
    assert_eq!(h.app.active_window, original);
    assert!(h
        .app
        .pane_qualifies_for_input(h.app.active_focused_pane_id().unwrap()));
}


/// Saves the workspace and fails the test, naming `step`, if the save is refused.
fn assert_save_ok(h: &mut HostHarness, step: &str) {
    assert!(h.app.save_workspace_now(), "workspace save failed after {step}");
}

fn focus_is_pane(h: &HostHarness, window: usize) -> bool {
    let w = &h.app.windows[window];
    w.focused_pane
        .is_some_and(|t| matches!(w.tree.tiles.get(t), Some(egui_tiles::Tile::Pane(_))))
}

/// Saves a three-pane workspace, then rewrites its file so the window's
/// `focused_pane` names the root container, as an older build could leave it.
fn save_workspace_with_container_focus(h: &mut HostHarness) -> std::path::PathBuf {
    let first = h.add_test_pane();
    h.focus_pane(first);
    h.run_frames(2);
    h.app.split_focused(true);
    h.app.split_focused(false);
    h.run_frames(2);
    assert_save_ok(h, "building the fixture workspace");
    let path = crate::workspace::workspace_path_in(h.profile_dir());
    let mut ws: crate::workspace::WorkspaceFile =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let root = ws.windows[0].tree.root().unwrap();
    assert!(matches!(
        ws.windows[0].tree.tiles.get(root),
        Some(egui_tiles::Tile::Container(_))
    ));
    ws.windows[0].focused_pane = Some(root);
    std::fs::write(&path, serde_json::to_string_pretty(&ws).unwrap()).unwrap();
    path
}



#[test]
fn closing_a_non_focused_pane_before_a_frame_leaves_a_pane_focused() {
    let mut h = HostHarness::new();
    let first = h.add_test_pane();
    h.focus_pane(first);
    h.run_frames(2);
    // No frame between splits: bare panes are wrapped by the next simplify.
    h.app.split_focused(true);
    h.app.split_focused(false);
    let w = h.app.active_window;
    let focused = h.app.windows[w].focused_pane.unwrap();
    let victim = h.app.windows[w]
        .tree
        .tiles
        .iter()
        .find_map(|(id, tile)| {
            (*id != focused && matches!(tile, egui_tiles::Tile::Pane(_))).then_some(*id)
        })
        .expect("a non-focused pane");
    h.app.close_tile(w, victim);
    assert!(
        focus_is_pane(&h, w),
        "focused_pane must be a Tile::Pane before any frame"
    );
}

#[test]
fn invalid_focus_on_disk_loads_healed() {
    let mut h = HostHarness::new();
    save_workspace_with_container_focus(&mut h);
    let loaded = crate::workspace::WorkspaceFile::load_from(h.profile_dir())
        .expect("invalid focus must heal, not be rejected");
    let window = &loaded.windows[0];
    let focus = window.focused_pane.expect("healed focus");
    assert!(matches!(
        window.tree.tiles.get(focus),
        Some(egui_tiles::Tile::Pane(_))
    ));
}

#[test]
fn invalid_focus_on_disk_does_not_block_later_saves_and_focus_survives_reload() {
    let mut h = HostHarness::new();
    let path = save_workspace_with_container_focus(&mut h);
    let on_disk_before = std::fs::read(&path).unwrap();
    assert_save_ok(&mut h, "a file on disk with container focus");
    assert_ne!(
        std::fs::read(&path).unwrap(),
        on_disk_before,
        "the save rewrote the file"
    );
    let w = h.app.active_window;
    let live = h.app.windows[w].focused_pane.expect("live focus");
    let reloaded = crate::workspace::WorkspaceFile::load_from(h.profile_dir()).expect("reload");
    assert_eq!(
        reloaded.windows[w].focused_pane,
        Some(live),
        "focused pane id survives save and reload"
    );
    assert!(matches!(
        reloaded.windows[w].tree.tiles.get(live),
        Some(egui_tiles::Tile::Pane(_))
    ));
}

// ── Stint 1230: every tree mutation leaves its window settled ─────────────


#[test]
fn split_focused_leaves_window_settled() {
    let mut h = HostHarness::new();
    let first = h.add_test_pane();
    h.focus_pane(first);
    h.run_frames(2);
    h.app
        .split_focused(true)
        .expect("split spawns a terminal");
    let w = h.app.active_window;
    h.assert_window_settled(w, "split_focused");
}


// ── Stint 1440: the split_with_new_pane_at callers and the portal inserts ──










#[test]
fn set_context_columns_leaves_window_settled() {
    let mut h = HostHarness::new();
    let a = h.add_test_pane();
    let b = h.add_test_pane();
    let c = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app
        .set_context_columns(context_id, vec![vec![a], vec![b, c]]);
    h.assert_window_settled(0, "set_context_columns");
}

/// egui simplifies the tree at the start of `Tree::ui`. A bare pane focused by
/// a path outside the settling method must still be focused by pane, not by
/// the Tabs container that took over its tile id, when the frame ends.
#[test]
fn render_frame_leaves_focus_on_a_pane_after_egui_simplify() {
    let mut h = HostHarness::new();
    let first = h.add_test_pane();
    h.focus_pane(first);
    h.run_frames(1);
    let second = h.add_test_pane();
    let window = &mut h.app.windows[0];
    let second_tile = window
        .tree
        .tiles
        .find_pane(&second)
        .expect("second has a tile");
    let root = window.tree.root.expect("window has a root");
    let split = window
        .tree
        .tiles
        .insert_horizontal_tile(vec![root, second_tile]);
    window.tree.root = Some(split);
    window.focused_pane = Some(second_tile);
    h.run_frames(1);
    assert!(
        focus_is_pane(&h, 0),
        "focus must name a pane after the frame's simplify"
    );
    assert_eq!(h.app.active_focused_pane_id(), Some(second));
}

// ── Stint 1340: a pane click clears the multi-pane selection ──────────────







