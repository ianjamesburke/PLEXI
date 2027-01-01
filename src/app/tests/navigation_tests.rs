use super::super::*;
use crate::host::context::Window;
use crate::testing::HostHarness;

fn second_window(context_id: u64, window_id: u64, pane_id: u64) -> Window {
    let mut tree = egui_tiles::Tree::empty("test_tree_2");
    let tile = tree.tiles.insert_pane(pane_id);
    tree.root = Some(tile);
    Window {
        name: "Context B".into(),
        path: crate::testing::scratch_context_root("context-b"),
        tree,
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 0,
        grid_y: 1,
        window_id,
        context_id,
    }
}


fn same_workspace_window_below(context_id: u64, window_id: u64, pane_id: u64) -> Window {
    let mut tree = egui_tiles::Tree::empty("test_tree_below");
    let tile = tree.tiles.insert_pane(pane_id);
    tree.root = Some(tile);
    Window {
        name: "Test".into(),
        path: crate::testing::scratch_context_root("context-b"),
        tree,
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 0,
        grid_y: 1,
        window_id,
        context_id,
    }
}

fn same_workspace_window_bottom(context_id: u64, window_id: u64, pane_id: u64) -> Window {
    let mut tree = egui_tiles::Tree::empty("test_tree_bottom");
    let tile = tree.tiles.insert_pane(pane_id);
    tree.root = Some(tile);
    Window {
        name: "Test".into(),
        path: crate::testing::scratch_context_root("context-b"),
        tree,
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 0,
        grid_y: 2,
        window_id,
        context_id,
    }
}

/// Regression guard for #791: pane_navigate with a pane in the active
/// window must set focused_pane and return true.
#[test]
fn pane_navigate_same_window_sets_focused_pane() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    assert!(h.app.pane_navigate(pane_id));
    assert_eq!(h.app.active_window, 0);
    assert!(h.app.windows[0].focused_pane.is_some());
}

/// Regression guard for #791: pane_navigate to a pane in window 1 must
/// update active_window to 1 (the missing piece before the fix).
#[test]
fn pane_navigate_cross_window_updates_active_window() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    h.app.windows.push(second_window(2, 2, 9901));
    h.app.router.push(crate::host::context::Context {
        name: "Context B".into(),
        root: crate::testing::scratch_context_root("context-b"),
        description: None,
        context_id: 2,
        parked: false,
    });

    assert_eq!(h.app.active_window, 0);
    assert!(h.app.pane_navigate(9901));
    assert_eq!(
        h.app.active_window, 1,
        "active_window must switch to window 1"
    );
    assert!(
        h.app.windows[1].focused_pane.is_some(),
        "focused_pane must be set on target window"
    );
}










/// Regression guard for #823: pane_navigate must also sync router.active_idx
/// so the sidebar context switcher reflects the new active context immediately.
#[test]
fn pane_navigate_cross_window_syncs_router() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    h.app.windows.push(second_window(2, 2, 9902));
    h.app.router.push(crate::host::context::Context {
        name: "Context B".into(),
        root: crate::testing::scratch_context_root("context-b"),
        description: None,
        context_id: 2,
        parked: false,
    });

    assert_eq!(h.app.router.active_idx(), 0);
    assert!(h.app.pane_navigate(9902));
    assert_eq!(
        h.app.router.active_idx(),
        1,
        "router must reflect new active context after pane_navigate"
    );
}


#[test]
fn list_panes_returns_ids_ascending() {
    let mut h = HostHarness::new();
    for _ in 0..6 {
        h.add_focused_terminal();
    }

    let list_file = crate::testing::reply::expect("plexi_test_pane_list_order_1828");
    h.inject_ipc(plexi_protocol::HostRequest::ListPanes {
        response_file: list_file.clone(),
        context_id: None,
    });
    h.app.drain_requests();

    let list_json =
        crate::testing::reply::read_to_string(&list_file).expect("ListPanes must write response file");
    let panes: Vec<serde_json::Value> = serde_json::from_str(&list_json).expect("valid JSON");
    let ids: Vec<u64> = panes.iter().filter_map(|p| p["id"].as_u64()).collect();
    assert!(ids.len() >= 6, "expected at least six panes, got {ids:?}");
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted, "pane list must be in ascending id order");
}


#[test]
fn navigate_down_at_vertical_boundary_jumps_to_last_window() {
    let mut h = HostHarness::new();
    let pane_a = h.add_test_pane();
    // Three windows: grid_y 0 (window 0), 1 (window 1), 2 (window 2).
    let context_id = h.app.windows[0].context_id;
    h.app
        .windows
        .push(same_workspace_window_below(context_id, 2, 9910)); // grid_y=1
    h.app
        .windows
        .push(same_workspace_window_bottom(context_id, 3, 9911)); // grid_y=2

    assert!(
        h.app.pane_navigate(pane_a),
        "pane_navigate must succeed to set up focus"
    );
    assert_eq!(h.app.active_window, 0);

    // Down from window 0 must jump directly to the LAST window (grid_y=2), not step to grid_y=1.
    h.app.navigate(crate::host::keys::Direction::Down);
    assert_eq!(
        h.app.active_window, 2,
        "navigate(Down) at vertical boundary must jump to last window"
    );
}

/// #1074: navigate(Up) at the vertical pane boundary jumps to the FIRST
/// window in the workspace list.
#[test]
fn navigate_up_at_vertical_boundary_jumps_to_first_window() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app
        .windows
        .push(same_workspace_window_below(context_id, 2, 9910)); // grid_y=1
    h.app
        .windows
        .push(same_workspace_window_bottom(context_id, 3, 9911)); // grid_y=2

    // Start from the middle window.
    assert_eq!(h.app.active_window, 0);
    h.app.active_window = 1;

    // Up from window 1 must jump to the FIRST window (grid_y=0).
    h.app.navigate(crate::host::keys::Direction::Up);
    assert_eq!(
        h.app.active_window, 0,
        "navigate(Up) at vertical boundary must jump to first window"
    );
}

/// Single-window workspace: navigate(Down) at boundary is a no-op —
/// the only window is both first and last.
#[test]
fn navigate_down_single_window_is_noop() {
    let mut h = HostHarness::new();
    let pane_a = h.add_test_pane();
    assert!(h.app.pane_navigate(pane_a), "pane_navigate must succeed");
    assert_eq!(h.app.active_window, 0);
    h.app.navigate(crate::host::keys::Direction::Down);
    assert_eq!(
        h.app.active_window, 0,
        "navigate(Down) in single-window workspace must not change active_window"
    );
}

/// Horizontal boundary (Left/Right) still falls through to page navigation unchanged.
#[test]
fn navigate_left_at_horizontal_boundary_still_page_navigates() {
    let mut h = HostHarness::new();
    let pane_a = h.add_test_pane();
    assert!(h.app.pane_navigate(pane_a), "pane_navigate must succeed");
    assert_eq!(h.app.active_window, 0);
    // No window to the left of (0,0) → Left is a no-op (not wrapped).
    h.app.navigate(crate::host::keys::Direction::Left);
    assert_eq!(
        h.app.active_window, 0,
        "Left at boundary must not change active_window"
    );
}

#[test]
fn directional_navigation_exits_zoom_only_when_navigation_succeeds() {
    // Tile ids are regenerated whenever the host layout is reconciled, so this
    // scenario tracks panes by PaneId rather than by TileId.
    fn zoomed_pane_id(h: &HostHarness) -> Option<PaneId> {
        let win = &h.app.windows[0];
        let tile = win.zoomed_pane?;
        match win.tree.tiles.get(tile) {
            Some(egui_tiles::Tile::Pane(pid)) => Some(*pid),
            _ => None,
        }
    }

    let mut h = HostHarness::new();
    let first = h.add_test_pane();
    h.focus_pane(first).run_frames(1);
    // The navigation source panes are terminals: view panes such as the file
    // browser own some Cmd+<letter> chords themselves before the host sees them.
    let second = h
        .app
        .split_focused(true)
        .expect("side-by-side split must create a neighboring column");
    h.run_frames(2).focus_pane(second);
    let third = h
        .app
        .split_focused(false)
        .expect("stacked split must create a pane below in the column");
    h.run_frames(2);
    let ctx = h.app.router.active().context_id;
    h.app
        .set_context_columns(ctx, vec![vec![first], vec![second, third]]);
    h.run_frames(2).focus_pane(second);

    // On non-macOS egui folds Cmd into Ctrl, so the default Cmd+H/J/K/L
    // navigation chords are identical to the Cmd+Ctrl+H/J/K/L pane-swap chords
    // and the earlier swap entries claim them. Drop the swap entries so this
    // test exercises navigation on every platform.
    h.app
        .binding_table
        .retain(|b| !matches!(b.action, crate::host::keys::Action::SwapPane(_)));

    let toggle_zoom_mods = egui::Modifiers {
        command: true,
        shift: true,
        ..Default::default()
    };

    // Down inside the column succeeds: focus moves and zoom exits.
    h.press_key(egui::Key::Enter, toggle_zoom_mods);
    assert_eq!(zoomed_pane_id(&h), Some(second));
    h.press_key(egui::Key::J, egui::Modifiers::COMMAND);
    assert_eq!(h.app.active_focused_pane_id(), Some(third));
    assert!(
        h.app.windows[0].zoomed_pane.is_none(),
        "moving within a column must exit zoom"
    );

    // Up from the lower pane succeeds and must not restore a stale zoom.
    h.press_key(egui::Key::Enter, toggle_zoom_mods);
    assert_eq!(zoomed_pane_id(&h), Some(third));
    h.press_key(egui::Key::K, egui::Modifiers::COMMAND);
    assert_eq!(h.app.active_focused_pane_id(), Some(second));
    assert!(
        h.app.windows[0].zoomed_pane.is_none(),
        "returning to the upper pane must not restore stale zoom"
    );

    // Left across columns succeeds and exits zoom.
    h.press_key(egui::Key::Enter, toggle_zoom_mods);
    assert_eq!(zoomed_pane_id(&h), Some(second));
    h.press_key(egui::Key::H, egui::Modifiers::COMMAND);
    assert_eq!(h.app.active_focused_pane_id(), Some(first));
    assert!(
        h.app.windows[0].zoomed_pane.is_none(),
        "moving to another column must exit zoom"
    );

    // Up at the top of the column is a boundary no-op that preserves zoom.
    h.focus_pane(second);
    h.press_key(egui::Key::Enter, toggle_zoom_mods);
    assert_eq!(zoomed_pane_id(&h), Some(second));
    h.press_key(egui::Key::K, egui::Modifiers::COMMAND);
    assert_eq!(h.app.active_focused_pane_id(), Some(second));
    assert_eq!(
        zoomed_pane_id(&h),
        Some(second),
        "a failed directional move must keep zoom"
    );

    let mut boundary = HostHarness::new();
    let only = boundary.add_test_pane();
    boundary.focus_pane(only).run_frames(1);
    let only_tile = boundary.app.windows[0]
        .tree
        .tiles
        .find_pane(&only)
        .expect("only pane must have a tile");
    boundary.app.windows[0].zoom_to(only_tile);
    boundary.press_key(egui::Key::H, egui::Modifiers::COMMAND);
    assert_eq!(boundary.app.active_window, 0);
    assert_eq!(boundary.app.windows[0].focused_pane, Some(only_tile));
    assert_eq!(
        boundary.app.windows[0].zoomed_pane,
        Some(only_tile),
        "a boundary no-op must preserve zoom"
    );
}

#[test]
fn toggle_zoom_requires_a_sibling_pane_in_the_active_window() {
    let mut h = HostHarness::new();
    let first = h.add_test_pane();
    h.focus_pane(first).run_frames(1);

    let toggle_zoom_mods = egui::Modifiers {
        command: true,
        shift: true,
        ..Default::default()
    };
    h.press_key(egui::Key::Enter, toggle_zoom_mods);
    assert!(
        h.app.windows[0].zoomed_pane.is_none(),
        "zoom must be ignored when the active window has only one pane"
    );

    let second = h
        .app
        .split_focused(false)
        .expect("split must create a sibling pane");
    h.run_frames(2).focus_pane(second);
    let second_tile = h.app.windows[0]
        .tree
        .tiles
        .find_pane(&second)
        .expect("second pane must have a tile");

    h.press_key(egui::Key::Enter, toggle_zoom_mods);
    assert_eq!(
        h.app.windows[0].zoomed_pane,
        Some(second_tile),
        "zoom must remain available once the active window has a sibling pane"
    );
}

/// GetPreviousPaneInfo returns the last live entry from pane_focus_history.
#[test]
fn get_previous_pane_info_returns_previous_pane() {
    let mut h = HostHarness::new();
    let pane_a = h.add_test_pane();
    let pane_b = h.add_test_pane();

    // Simulate: user was in pane_a, moved to pane_b (pushes pane_a's tile into history).
    let tile_a = h.app.windows[0]
        .tree
        .tiles
        .find_pane(&pane_a)
        .expect("tile_a must exist");
    let window_id = h.app.windows[0].window_id;
    h.app.pane_focus_history.push((window_id, tile_a));

    let resp_file = crate::testing::reply::expect("plexi_test_prev_pane_info");

    h.inject_ipc(plexi_protocol::HostRequest::GetPreviousPaneInfo {
        response_file: resp_file.clone(),
        steps: 1,
    });
    h.app.drain_requests();

    let json = crate::testing::reply::read_to_string(&resp_file).expect("response file must be written");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert!(v.get("error").is_none(), "unexpected error: {json}");
    assert_eq!(
        v["id"].as_u64(),
        Some(pane_a),
        "previous pane must be pane_a, not pane_b; got: {json}"
    );
    let _ = pane_b;
}

/// GetPreviousPaneInfo skips stale tile entries (tile no longer in tree) and
/// falls through to the next valid entry.
#[test]
fn get_previous_pane_info_skips_stale_tile() {
    let mut h = HostHarness::new();
    let pane_a = h.add_test_pane();
    let window_id = h.app.windows[0].window_id;

    // Push a stale (nonexistent) tile first, then a valid one.
    let stale_tile = egui_tiles::TileId::from_u64(99999);
    let tile_a = h.app.windows[0]
        .tree
        .tiles
        .find_pane(&pane_a)
        .expect("tile_a must exist");
    h.app.pane_focus_history.push((window_id, tile_a)); // older: pane_a
    h.app.pane_focus_history.push((window_id, stale_tile)); // newer (but stale)

    let resp_file = crate::testing::reply::expect("plexi_test_prev_pane_stale");

    h.inject_ipc(plexi_protocol::HostRequest::GetPreviousPaneInfo {
        response_file: resp_file.clone(),
        steps: 1,
    });
    h.app.drain_requests();

    let json = crate::testing::reply::read_to_string(&resp_file).expect("response file must be written");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert!(
        v.get("error").is_none(),
        "unexpected error after stale skip: {json}"
    );
    assert_eq!(
        v["id"].as_u64(),
        Some(pane_a),
        "must fall through to pane_a after skipping stale tile; got: {json}"
    );
}

/// GetPreviousPaneInfo returns an error JSON when history is empty.
#[test]
fn get_previous_pane_info_empty_history_returns_error() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    assert!(
        h.app.pane_focus_history.is_empty(),
        "history must start empty"
    );

    let resp_file = crate::testing::reply::expect("plexi_test_prev_pane_empty");

    h.inject_ipc(plexi_protocol::HostRequest::GetPreviousPaneInfo {
        response_file: resp_file.clone(),
        steps: 1,
    });
    h.app.drain_requests();

    let json =
        crate::testing::reply::read_to_string(&resp_file).expect("response file must be written even on error");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert!(
        v.get("error").is_some(),
        "expected error field in response; got: {json}"
    );
}

/// GetPreviousPaneInfo with steps=2 skips the immediately previous pane and
/// returns the one two hops back.
#[test]
fn get_previous_pane_info_steps_two_returns_second_pane() {
    let mut h = HostHarness::new();
    let pane_a = h.add_test_pane();
    let pane_b = h.add_test_pane();
    let window_id = h.app.windows[0].window_id;

    let tile_a = h.app.windows[0]
        .tree
        .tiles
        .find_pane(&pane_a)
        .expect("tile_a must exist");
    let tile_b = h.app.windows[0]
        .tree
        .tiles
        .find_pane(&pane_b)
        .expect("tile_b must exist");

    // History order (oldest first): pane_a, pane_b.
    // Reversed: pane_b is step 1, pane_a is step 2.
    h.app.pane_focus_history.push((window_id, tile_a));
    h.app.pane_focus_history.push((window_id, tile_b));

    let resp_file = crate::testing::reply::expect("plexi_test_prev_pane_steps2");

    h.inject_ipc(plexi_protocol::HostRequest::GetPreviousPaneInfo {
        response_file: resp_file.clone(),
        steps: 2,
    });
    h.app.drain_requests();

    let json = crate::testing::reply::read_to_string(&resp_file).expect("response file must be written");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert!(v.get("error").is_none(), "unexpected error: {json}");
    assert_eq!(
        v["id"].as_u64(),
        Some(pane_a),
        "step 2 must return pane_a (2 hops back); got: {json}"
    );
}

/// GetPreviousPaneInfo returns an error when steps exceeds available valid history.
#[test]
fn get_previous_pane_info_steps_exceeds_history_returns_error() {
    let mut h = HostHarness::new();
    let pane_a = h.add_test_pane();
    let window_id = h.app.windows[0].window_id;

    let tile_a = h.app.windows[0]
        .tree
        .tiles
        .find_pane(&pane_a)
        .expect("tile_a must exist");
    h.app.pane_focus_history.push((window_id, tile_a));

    let resp_file = crate::testing::reply::expect("plexi_test_prev_pane_steps_overflow");

    // Only 1 valid entry in history; requesting step 5 should error.
    h.inject_ipc(plexi_protocol::HostRequest::GetPreviousPaneInfo {
        response_file: resp_file.clone(),
        steps: 5,
    });
    h.app.drain_requests();

    let json =
        crate::testing::reply::read_to_string(&resp_file).expect("response file must be written even on error");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert!(
        v.get("error").is_some(),
        "expected error when steps exceeds history; got: {json}"
    );
}

// ── `[launch] on_launch` dedup policy (#0336) ───────────────────────────────










// ── Assistant: one instance + conversation per context (stint 0538) ─────────








/// Two panes on top, four below, built with the real split keys.
/// Returns (window tile tree's pane ids: top-left, top-right, bottom ×4).
fn two_over_four(h: &mut HostHarness) -> (u64, u64, Vec<u64>) {
    let top_left = h.add_test_pane();
    h.focus_pane(top_left);
    h.run_frames(3);
    let split = |h: &mut HostHarness, modifiers: egui::Modifiers| {
        h.press_key(egui::Key::D, modifiers);
        h.run_frames(3);
        h.app.active_focused_pane_id().expect("split pane focused")
    };
    let bottom0 = split(h, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT);
    h.focus_pane(top_left);
    h.run_frames(2);
    let top_right = split(h, egui::Modifiers::COMMAND);
    h.focus_pane(bottom0);
    h.run_frames(2);
    let mut bottom = vec![bottom0];
    for _ in 0..3 {
        bottom.push(split(h, egui::Modifiers::COMMAND));
    }
    (top_left, top_right, bottom)
}

/// Stint 1519: at the edge of a row, Left or Right never jumps to a pane in
/// another row (Cmd+J/K own row changes); inside the row and between rows,
/// moves still reach the overlapping neighbour.
#[test]
fn horizontal_move_at_a_row_edge_never_changes_row() {
    use crate::host::keys::Direction;
    let mut h = HostHarness::new();
    let (top_left, top_right, bottom) = two_over_four(&mut h);
    let from = |h: &mut HostHarness, pane: u64, dir: Direction| {
        h.focus_pane(pane);
        h.run_frames(2);
        h.app.navigate(dir);
        h.app.active_focused_pane_id()
    };
    assert_eq!(
        from(&mut h, top_right, Direction::Right),
        Some(top_right),
        "Right at the top row's right edge jumped to another row"
    );
    assert_eq!(
        from(&mut h, top_left, Direction::Left),
        Some(top_left),
        "Left at the top row's left edge jumped to another row"
    );
    assert_eq!(from(&mut h, top_left, Direction::Right), Some(top_right));
    assert_eq!(from(&mut h, bottom[1], Direction::Right), Some(bottom[2]));
    let below = from(&mut h, top_right, Direction::Down).expect("a pane below");
    assert!(
        bottom[2..].contains(&below),
        "Down from top-right reaches a pane under it"
    );
}
