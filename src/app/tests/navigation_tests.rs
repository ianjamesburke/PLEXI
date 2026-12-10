use super::super::*;
use crate::host::context::Window;
use crate::host::keys::Direction;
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
        tree_history: Default::default(),
    }
}

fn same_workspace_window_right(context_id: u64, window_id: u64) -> Window {
    Window {
        name: "Window B".into(),
        path: crate::testing::scratch_context_root("window-b"),
        tree: egui_tiles::Tree::empty("test_tree_right"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id,
        context_id,
        tree_history: Default::default(),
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
        tree_history: Default::default(),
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
        tree_history: Default::default(),
    }
}

/// Set up the child half of a conjoined agent view without spawning a PTY.
/// The parent remains in window 0; window 1 is the active child sub-context.
fn conjoined_navigation_fixture(h: &mut HostHarness) -> (u64, egui_tiles::TileId, u64) {
    let parent = h.add_test_pane();
    let child_context_id = h.app.windows[0].context_id + 1;
    h.app
        .windows
        .push(same_workspace_window_right(child_context_id, 2));
    h.app.router.push(crate::host::context::Context {
        name: "Agent tools".into(),
        root: crate::testing::scratch_context_root("agent-tools"),
        description: None,
        context_id: child_context_id,
        parent_id: Some(h.app.windows[0].context_id),
        depth: 1,
        parked: false,
    });
    let (child_tile, child) = h.app.add_view_pane_in_window(1, "child");
    h.app.active_window = 1;
    h.app.router.set_active(1);
    h.app.windows[1].focused_pane = Some(child_tile);
    h.app.conjoined_contexts.insert(child_context_id, parent);
    (parent, child_tile, child)
}

#[test]
fn conjoined_strip_keyboard_navigation_routes_input_and_restores_context() {
    use crate::app::input_owner::InputOwner;
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let parent_context = h.app.router.active().context_id;
    let child_context = parent_context + 1;
    h.app
        .windows
        .push(same_workspace_window_right(child_context, 2));
    h.app.router.push(crate::host::context::Context {
        name: "Agent tools".into(),
        root: crate::testing::scratch_context_root("agent-tools"),
        description: None,
        context_id: child_context,
        parent_id: Some(parent_context),
        depth: 1,
        parked: false,
    });
    h.app.active_window = 1;
    h.app.router.set_active(1);
    let (tile, top) = h.app.add_view_pane_in_window(1, "top");
    h.app.windows[1].focused_pane = Some(tile);
    h.run_frames(2);
    let child = h
        .app
        .split_focused(true, None, false, false, None)
        .expect("child terminal");
    h.app.conjoined_contexts.insert(child_context, parent);
    h.app.focus_pane_in_strip(child);
    h.run_frames(2);
    assert!(h
        .app
        .strip_for_context(child_context)
        .columns
        .iter()
        .any(|column| column.panes == vec![top, child]));
    assert!(h.app.dive_into_agent_children(parent));
    h.run_frames(2);
    let command = egui::Modifiers::MAC_CMD | egui::Modifiers::COMMAND;
    assert_eq!(h.app.host_input_owner(), InputOwner::Pane(parent));
    h.press_key(egui::Key::L, command);
    h.run_frames(2);
    assert_eq!(h.app.host_input_owner(), InputOwner::Pane(child));
    assert_eq!(h.app.visual_owner_pane(), Some(child));
    assert_eq!(h.app.router.active().context_id, child_context);
    assert_eq!(h.app.active_window, 1);
    let backend = &mut h.app.windows[1]
        .panes
        .get_mut(&child)
        .unwrap()
        .as_terminal_mut()
        .unwrap()
        .backend;
    backend.enable_input_tap();
    h.press_key(egui::Key::Tab, egui::Modifiers::NONE);
    let backend = &mut h.app.windows[1]
        .panes
        .get_mut(&child)
        .unwrap()
        .as_terminal_mut()
        .unwrap()
        .backend;
    assert_eq!(backend.take_input_tap(), b"\x09");
    assert!(h.app.switch_to_context_restoring_last_pane(parent_context));
    assert!(h.app.switch_to_context_restoring_last_pane(child_context));
    h.run_frames(2);
    assert_eq!(h.app.host_input_owner(), InputOwner::Pane(child));
    h.press_key(egui::Key::H, command);
    h.run_frames(2);
    assert_eq!(h.app.host_input_owner(), InputOwner::Pane(parent));
    assert_eq!(h.app.visual_owner_pane(), Some(parent));
    assert_eq!(h.app.router.active().context_id, child_context);
    assert_eq!(h.app.active_window, 1);
    h.terminal_backend(parent).enable_input_tap();
    h.press_key(egui::Key::Tab, egui::Modifiers::NONE);
    assert_eq!(h.terminal_backend(parent).take_input_tap(), b"\x09");
    assert_eq!(h.app.windows[0].context_id, parent_context);
    assert_eq!(h.app.windows[1].context_id, child_context);
    assert!(h.app.windows[0].panes.contains_key(&parent));
    assert!(h.app.windows[1].panes.contains_key(&child));
}

#[test]
fn navigate_right_moves_from_conjoined_parent_to_last_focused_child() {
    let mut h = HostHarness::new();
    let (parent, child_tile, child) = conjoined_navigation_fixture(&mut h);
    h.app.conjoined_parent_focus = Some(parent);

    assert!(h.app.navigate(crate::host::keys::Direction::Right));

    assert_eq!(h.app.conjoined_parent_focus, None);
    assert_eq!(h.app.windows[1].focused_pane, Some(child_tile));
    assert_eq!(h.app.fleet_focused_pane(), Some(child));
}

#[test]
fn navigate_right_from_conjoined_parent_falls_back_to_first_child() {
    let mut h = HostHarness::new();
    let (parent, child_tile, child) = conjoined_navigation_fixture(&mut h);
    h.app.windows[1].focused_pane = None;
    h.app.conjoined_parent_focus = Some(parent);

    assert!(h.app.navigate(crate::host::keys::Direction::Right));

    assert_eq!(h.app.conjoined_parent_focus, None);
    assert_eq!(h.app.windows[1].focused_pane, Some(child_tile));
    assert_eq!(h.app.fleet_focused_pane(), Some(child));
}

#[test]
fn navigate_left_from_child_boundary_focuses_conjoined_parent() {
    let mut h = HostHarness::new();
    let (parent, child_tile, _child) = conjoined_navigation_fixture(&mut h);

    assert!(h.app.navigate(crate::host::keys::Direction::Left));

    assert_eq!(h.app.conjoined_parent_focus, Some(parent));
    assert_eq!(h.app.windows[1].focused_pane, Some(child_tile));
    assert_eq!(h.app.fleet_focused_pane(), Some(parent));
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
        parent_id: None,
        depth: 0,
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

#[test]
fn closing_focused_pane_in_background_window_keeps_nearest_sibling_focused() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app
        .windows
        .push(same_workspace_window_right(context_id, 2));

    let (left_tile, left_pane) = h.app.add_view_pane_in_window(1, "left");
    let (right_tile, right_pane) = h.app.add_view_pane_in_window(1, "right");
    let root = h.app.windows[1]
        .tree
        .tiles
        .insert_horizontal_tile(vec![left_tile, right_tile]);
    h.app.windows[1].tree.root = Some(root);
    h.app.windows[1].focused_pane = Some(right_tile);

    h.app.close_pane_by_id(right_pane);

    // Compared by pane identity: simplify re-wraps panes in Tabs and re-ids tiles.
    let focus = h.app.windows[1].focused_pane.expect("B keeps a focus");
    assert!(matches!(
        h.app.windows[1].tree.tiles.get(focus),
        Some(egui_tiles::Tile::Pane(_))
    ));
    assert_eq!(
        PlexiApp::find_pane_in_tile(&h.app.windows[1].tree, focus),
        Some(left_pane),
        "closing B's focused pane must focus its explicit sibling while A stays active"
    );
    assert_eq!(
        h.app.active_window, 0,
        "background close must not steal focus"
    );
    assert!(h.app.windows[1].panes.contains_key(&left_pane));
}

#[test]
fn closing_background_pane_in_background_window_preserves_its_focus() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app
        .windows
        .push(same_workspace_window_right(context_id, 2));

    let (left_tile, left_pane) = h.app.add_view_pane_in_window(1, "left");
    let (right_tile, right_pane) = h.app.add_view_pane_in_window(1, "right");
    let root = h.app.windows[1]
        .tree
        .tiles
        .insert_horizontal_tile(vec![left_tile, right_tile]);
    h.app.windows[1].tree.root = Some(root);
    h.app.windows[1].focused_pane = Some(left_tile);

    h.app.close_pane_by_id(right_pane);

    // Compared by pane identity: simplify re-wraps panes in Tabs and re-ids tiles.
    let focus = h.app.windows[1].focused_pane.expect("B keeps a focus");
    assert!(matches!(
        h.app.windows[1].tree.tiles.get(focus),
        Some(egui_tiles::Tile::Pane(_))
    ));
    assert_eq!(
        PlexiApp::find_pane_in_tile(&h.app.windows[1].tree, focus),
        Some(left_pane),
        "closing a background pane must preserve B's focused sibling"
    );
    assert_eq!(
        h.app.active_window, 0,
        "background close must not steal focus"
    );
}

/// Stint 1251: B's left (A) and right (C) neighbours are equally adjacent, so
/// window-local history breaks the tie; history no longer outranks adjacency.
#[test]
fn close_focused_pane_uses_history_as_neighbour_tie_break_and_keeps_successor_visible() {
    let mut h = HostHarness::new();
    let a = h.add_test_pane();
    let b = h.add_test_pane();
    let c = h.add_test_pane();
    let d = h.add_test_pane();
    let e = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app
        .set_context_columns(context_id, vec![vec![a], vec![b], vec![c, d], vec![e]]);

    // A second window in the same context must not become a close target.
    h.app
        .windows
        .push(same_workspace_window_right(context_id, 2));
    let (other_tile, _other_pane) = h.app.add_view_pane_in_window(1, "other");
    let main_window_id = h.app.windows[0].window_id;
    let other_window_id = h.app.windows[1].window_id;

    h.app.focus_pane_in_strip(a);
    h.run_frames(2);
    assert!(h.app.navigate_columns_strip(Direction::Right));
    assert_eq!(h.app.active_focused_pane_id(), Some(b));
    let b_tile = h.app.windows[0].tree.tiles.find_pane(&b).unwrap();
    h.app.pane_focus_history.push((other_window_id, other_tile));
    h.app.pane_focus_history.push((
        main_window_id,
        h.app.windows[0].tree.tiles.find_pane(&a).unwrap(),
    ));
    h.app.close_pane_by_id(b);
    assert_eq!(h.app.active_focused_pane_id(), Some(a));
    assert_eq!(h.app.active_window, 0);
    assert_eq!(h.app.windows[1].focused_pane, None);
    assert!(h.app.windows[0].tree.tiles.get(b_tile).is_none());

    // No history: close the bottom tile of a stack and choose the pane above.
    h.app.pane_focus_history.clear();
    h.app.focus_pane_in_strip(d);
    h.app.close_pane_by_id(d);
    assert_eq!(h.app.active_focused_pane_id(), Some(c));

    // No history and no same-column sibling: prefer the left adjacent column.
    h.app.pane_focus_history.clear();
    h.app.focus_pane_in_strip(e);
    h.app.close_pane_by_id(e);
    assert_eq!(h.app.active_focused_pane_id(), Some(c));
    let c_column = h
        .app
        .columns_for_context(context_id)
        .into_iter()
        .find(|column| column.panes.contains(&c))
        .unwrap()
        .index;
    let offset = h.app.strip_offset_for(context_id);
    assert!(
        c_column >= offset && c_column < offset + 2,
        "close target column must remain in the visible strip"
    );
}

/// Push `panes` onto the focus history of window 0, oldest first.
fn push_history(h: &mut HostHarness, panes: &[u64]) {
    let window_id = h.app.windows[0].window_id;
    for pane in panes {
        let tile = h.app.windows[0]
            .tree
            .tiles
            .find_pane(pane)
            .expect("history pane has a tile");
        h.app.pane_focus_history.push((window_id, tile));
    }
}

/// Stint 1251 (Ian's three-pane case): terminal | explorer | editor. Closing
/// the focused editor focuses the adjacent explorer even though the newest
/// focus-history entry is the far-left terminal.
#[test]
fn close_focused_rightmost_column_focuses_adjacent_column_over_history() {
    let mut h = HostHarness::new();
    let terminal = h.add_test_pane();
    let explorer = h.add_test_pane();
    let editor = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app.set_context_columns(
        context_id,
        vec![vec![terminal], vec![explorer], vec![editor]],
    );
    push_history(&mut h, &[terminal]);
    assert!(h.app.focus_pane_in_strip(editor));

    h.app.close_pane_by_id(editor);

    assert_eq!(
        h.app.active_focused_pane_id(),
        Some(explorer),
        "closing the editor must focus the explorer next to it, not the terminal"
    );
}

/// Stint 1251: the three-pane case with no focus history also lands on the
/// adjacent explorer.
#[test]
fn close_focused_rightmost_column_without_history_focuses_adjacent_column() {
    let mut h = HostHarness::new();
    let terminal = h.add_test_pane();
    let explorer = h.add_test_pane();
    let editor = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app.set_context_columns(
        context_id,
        vec![vec![terminal], vec![explorer], vec![editor]],
    );
    h.app.pane_focus_history.clear();
    assert!(h.app.focus_pane_in_strip(editor));

    h.app.close_pane_by_id(editor);

    assert_eq!(h.app.active_focused_pane_id(), Some(explorer));
}

/// Stint 1251: in a vertical stack the panes above and below are equally
/// adjacent. With no history the pane below wins.
#[test]
fn close_focused_middle_of_stack_without_history_focuses_pane_below() {
    let mut h = HostHarness::new();
    let top = h.add_test_pane();
    let middle = h.add_test_pane();
    let bottom = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app
        .set_context_columns(context_id, vec![vec![top, middle, bottom]]);
    h.app.pane_focus_history.clear();
    assert!(h.app.focus_pane_in_strip(middle));

    h.app.close_pane_by_id(middle);

    assert_eq!(h.app.active_focused_pane_id(), Some(bottom));
}

/// Stint 1251: history breaks the tie between the equally adjacent panes
/// above and below, and a newer history entry for a non-adjacent pane does not
/// pull focus away from the neighbours.
#[test]
fn close_focused_middle_of_stack_uses_history_only_between_neighbours() {
    let mut h = HostHarness::new();
    let top = h.add_test_pane();
    let middle = h.add_test_pane();
    let bottom = h.add_test_pane();
    let other = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app
        .set_context_columns(context_id, vec![vec![top, middle, bottom], vec![other]]);
    push_history(&mut h, &[top, other]);
    assert!(h.app.focus_pane_in_strip(middle));

    h.app.close_pane_by_id(middle);

    assert_eq!(
        h.app.active_focused_pane_id(),
        Some(top),
        "history picks top over bottom; the newer non-adjacent entry must not win"
    );
}

#[test]
fn page_arrival_repairs_focusless_destination_before_lateral_navigation() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app
        .windows
        .push(same_workspace_window_right(context_id, 2));
    let (left_tile, left_pane) = h.app.add_view_pane_in_window(1, "left");
    let (right_tile, right_pane) = h.app.add_view_pane_in_window(1, "right");
    let root = h.app.windows[1]
        .tree
        .tiles
        .insert_horizontal_tile(vec![left_tile, right_tile]);
    h.app.windows[1].tree.root = Some(root);

    // Lay out B once so its geometric left/right relationship is real, then
    // restore the persisted focusless state before navigating into it.
    h.app.active_window = 1;
    h.run_frames(1);
    h.app.active_window = 0;
    h.app.windows[1].focused_pane = None;
    let left_tile = h.app.windows[1]
        .tree
        .tiles
        .find_pane(&left_pane)
        .expect("left pane must remain in B's tree after layout");
    let right_tile = h.app.windows[1]
        .tree
        .tiles
        .find_pane(&right_pane)
        .expect("right pane must remain in B's tree after layout");
    assert_eq!(h.app.leftmost_pane_in_window(1), Some(left_tile));

    assert!(h.app.navigate(crate::host::keys::Direction::Right));

    assert_eq!(h.app.active_window, 1);
    assert_eq!(
        h.app.windows[1].focused_pane,
        Some(left_tile),
        "arrival must select B's leftmost pane; left={:?} right={:?}",
        h.app.windows[1].tree.tiles.rect(left_tile),
        h.app.windows[1].tree.tiles.rect(right_tile),
    );
    assert!(h.app.navigate(crate::host::keys::Direction::Right));
    assert_eq!(h.app.active_window, 1, "lateral navigation must stay in B");
    assert_eq!(h.app.windows[1].focused_pane, Some(right_tile));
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
        parent_id: None,
        depth: 0,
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

/// Regression guard for #878: `SendToPane` must search all windows, not just
/// `self.windows[self.active_window]`. Before the fix, a pane in window 1
/// returned "not found" when `active_window == 0`.
///
/// Strategy: insert an View pane into a second window, keep `active_window = 0`,
/// inject `SendToPane` targeting that pane. View panes accept text through the
/// production egui input path, so success plus cross-window focus proves the
/// lookup reached the target instead of returning "not found".

#[test]
fn pane_info_and_list_include_agent_state() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();

    h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
        pane_id,
        state: plexi_protocol::AgentState::Working,
        agent: "claude-code".to_string(),
        detail: Some("Bash: cargo test".to_string()),
        session_id: Some("session-33".to_string()),
        event: None,
        blocked_reason: None,
        hook: None,
    });
    h.app.drain_pane_cmd_channel();

    let info_file = crate::testing::reply::expect("plexi_test_pane_info_agent_2119");
    h.inject_ipc(plexi_protocol::HostRequest::GetPaneInfo {
        pane_id,
        response_file: info_file.clone(),
    });
    h.app.drain_pane_cmd_channel();

    let info_json =
        crate::testing::reply::read_to_string(&info_file).expect("GetPaneInfo must write response file");
    let info: serde_json::Value = serde_json::from_str(&info_json).expect("valid pane info JSON");
    assert_eq!(info["agent"]["pane_id"], pane_id);
    assert_eq!(info["agent"]["state"], "working");
    assert_eq!(info["agent"]["agent"], "claude-code");
    assert_eq!(info["agent"]["detail"], "Bash: cargo test");
    assert_eq!(info["agent"]["session_id"], "session-33");

    let list_file = crate::testing::reply::expect("plexi_test_pane_list_agent_2119");
    h.inject_ipc(plexi_protocol::HostRequest::ListPanes {
        response_file: list_file.clone(),
        context_id: None,
    });
    h.app.drain_pane_cmd_channel();

    let list_json =
        crate::testing::reply::read_to_string(&list_file).expect("ListPanes must write response file");
    let panes: Vec<serde_json::Value> = serde_json::from_str(&list_json).expect("valid JSON");
    let pane = panes
        .iter()
        .find(|pane| pane["id"].as_u64() == Some(pane_id))
        .expect("pane must be present in pane list");
    assert_eq!(pane["agent"]["pane_id"], pane_id);
    assert_eq!(pane["agent"]["state"], "working");
    assert_eq!(pane["agent"]["agent"], "claude-code");
    assert_eq!(pane["agent"]["detail"], "Bash: cargo test");
    assert_eq!(pane["agent"]["session_id"], "session-33");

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
    h.app.drain_pane_cmd_channel();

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
fn get_agent_states_preserves_non_terminal_reports_and_overrides_terminal_exit_failure() {
    let mut h = HostHarness::new();
    let terminal_pane = h.add_focused_terminal();
    let view_pane = h.add_test_pane();

    h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
        pane_id: view_pane,
        state: plexi_protocol::AgentState::Blocked,
        agent: "claude-code".to_string(),
        detail: Some("waiting for review".to_string()),
        session_id: None,
        event: None,
        blocked_reason: None,
        hook: None,
    });
    h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
        pane_id: terminal_pane,
        state: plexi_protocol::AgentState::Working,
        agent: "pi".to_string(),
        detail: Some("building2".to_string()),
        session_id: None,
        event: None,
        blocked_reason: None,
        hook: None,
    });
    h.app.drain_pane_cmd_channel();

    {
        let terminal = h.app.windows[0]
            .panes
            .get_mut(&terminal_pane)
            .expect("pane must remain present")
            .as_terminal_mut()
            .expect("test pane is terminal");
        terminal.exited = true;
        terminal.exit_status = Some(crate::host::pane_lifecycle::ExitStatus::Code(3));
    }

    let states_file = crate::testing::reply::expect("plexi_test_agent_states_2119");
    h.inject_ipc(plexi_protocol::HostRequest::GetAgentStates {
        response_file: states_file.clone(),
    });
    h.app.drain_pane_cmd_channel();

    let states_json =
        crate::testing::reply::read_to_string(&states_file).expect("GetAgentStates must write response file");
    let states: Vec<serde_json::Value> = serde_json::from_str(&states_json).expect("valid JSON");
    assert_eq!(states.len(), 2);
    let plugin_state = states
        .iter()
        .find(|state| state["pane_id"].as_u64() == Some(view_pane))
        .expect("non-terminal agent report must remain visible");
    assert_eq!(plugin_state["state"], "blocked");
    assert_eq!(plugin_state["agent"], "claude-code");
    assert_eq!(plugin_state["detail"], "waiting for review");
    assert!(plugin_state["session_id"].is_null());

    let terminal_state = states
        .iter()
        .find(|state| state["pane_id"].as_u64() == Some(terminal_pane))
        .expect("terminal agent report must remain visible");
    assert_eq!(terminal_state["state"], "failed");
    assert_eq!(terminal_state["agent"], "pi");
    assert_eq!(terminal_state["detail"], "exited (3)");
    assert!(terminal_state["session_id"].is_null());

    let info_file = crate::testing::reply::expect("info");
    let list_file = crate::testing::reply::expect("list");
    let fleet_file = crate::testing::reply::expect("fleet");
    h.inject_ipc(plexi_protocol::HostRequest::GetPaneInfo {
        pane_id: terminal_pane,
        response_file: info_file.clone(),
    });
    h.inject_ipc(plexi_protocol::HostRequest::ListPanes {
        response_file: list_file.clone(),
        context_id: None,
    });
    h.inject_ipc(plexi_protocol::HostRequest::AgentFleet {
        filter: plexi_protocol::FleetFilter::All,
        response_file: fleet_file.clone(),
    });
    h.app.drain_pane_cmd_channel();
    let fleet_json = crate::testing::reply::read_to_string(&fleet_file).unwrap();
    assert!(fleet_json.contains("exited (3)"));
    let info: serde_json::Value =
        serde_json::from_str(&crate::testing::reply::text(&info_file)).unwrap();
    let list: Vec<serde_json::Value> =
        serde_json::from_str(&crate::testing::reply::text(&list_file)).unwrap();
    let entry = list.iter().find(|p| p["id"] == terminal_pane).unwrap();
    assert_eq!(info["agent"]["state"], "failed");
    assert_eq!(entry["agent"]["state"], "failed");
    let fleet = h.app.agents_view(plexi_protocol::FleetFilter::All);
    assert_eq!(
        fleet.tasks[0].rows[0].display_state,
        crate::agent::fleet::DisplayState::Failed
    );

    let terminal = h.app.windows[0]
        .panes
        .get_mut(&terminal_pane)
        .unwrap()
        .as_terminal_mut()
        .unwrap();
    let failed_session = terminal.build_saved_agent_session().unwrap();
    assert_eq!(
        failed_session.last_state,
        plexi_protocol::AgentState::Failed
    );
    terminal.standby_session = Some(failed_session);
    terminal.agent_completed = true;
    assert_eq!(
        terminal.build_saved_agent_session().unwrap().last_state,
        plexi_protocol::AgentState::Completed
    );
    assert_eq!(
        terminal
            .build_history_record(1, "test", std::path::PathBuf::new())
            .unwrap()
            .last_state,
        plexi_protocol::AgentState::Completed
    );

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
        .split_focused(true, None, false, false, None)
        .expect("side-by-side split must create a neighboring column");
    h.run_frames(2).focus_pane(second);
    let third = h
        .app
        .split_focused(false, None, false, false, None)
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
        .split_focused(false, None, false, false, None)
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
    h.app.drain_pane_cmd_channel();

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
    h.app.drain_pane_cmd_channel();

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
    h.app.drain_pane_cmd_channel();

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
    h.app.drain_pane_cmd_channel();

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
    h.app.drain_pane_cmd_channel();

    let json =
        crate::testing::reply::read_to_string(&resp_file).expect("response file must be written even on error");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert!(
        v.get("error").is_some(),
        "expected error when steps exceeds history; got: {json}"
    );
}

// ── `[launch] on_launch` dedup policy (#0336) ───────────────────────────────

/// An empty window in `context_id`, ready for `add_view_pane_in_window`.
fn empty_window(context_id: u64, window_id: u64) -> Window {
    Window {
        name: "Ctx".into(),
        path: crate::testing::scratch_context_root("context-b"),
        tree: egui_tiles::Tree::empty("on_launch_test"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 0,
        grid_y: 1,
        window_id,
        context_id,
        tree_history: Default::default(),
    }
}

fn context_b(context_id: u64) -> crate::host::context::Context {
    crate::host::context::Context {
        name: "Context B".into(),
        root: crate::testing::scratch_context_root("context-b"),
        description: None,
        context_id,
        parent_id: None,
        depth: 0,
        parked: false,
    }
}

/// Build an `PluginRegistry` holding a single plugin `id` with the given `on_launch`
/// policy, staged from a real manifest so it exercises the same load path as
/// production. The returned `TempDir` must be kept alive by the caller.
fn registry_with_on_launch(
    id: &str,
    on_launch: &str,
) -> (tempfile::TempDir, crate::app::registry::PluginRegistry) {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let global = tmp.path().join("global-apps");
    let plugin_dir = global.join(id);
    std::fs::create_dir_all(&plugin_dir).expect("plugin dir");
    std::fs::write(
        plugin_dir.join("manifest.toml"),
        format!(
            "schema_version = 2\n\n[launch]\non_launch = \"{on_launch}\"\n\n[plugin]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"0.0.1\"\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
        ),
    )
    .expect("manifest");
    std::fs::write(plugin_dir.join("main.py"), "#!/usr/bin/env python3\n").expect("entry");
    let registry = crate::app::registry::PluginRegistry::load_with_global(tmp.path(), &global);
    assert!(
        registry.get(id).is_some(),
        "staged plugin '{id}' must load into the registry"
    );
    (tmp, registry)
}

/// The on-launch decision for a planted test pane. These panes have no guest
/// and so no host-owned origin, so the policy runs by manifest id alone; origin
/// matching is pinned in `plugin_admission_tests` with real guests (stint 1398).
fn focus_planted(h: &mut HostHarness, id: &str, context: u64) -> Option<PaneId> {
    let policy = h
        .app
        .registries
        .view_for_context(context, &h.app.router)
        .on_launch_for(id);
    h.app
        .focus_for_on_launch(
            policy,
            id,
            crate::pane_ops::create::OriginQuery::Any,
            context,
            &[],
            None,
        )
}

/// `focus_existing`: relaunching a plugin that is already open in a *different*
/// context focuses the existing pane and jumps to its context instead of
/// spawning a second instance.
#[test]
fn on_launch_focus_existing_focuses_cross_context_instead_of_spawning() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane(); // window 0, context 1

    h.app.windows.push(empty_window(2, 2)); // window index 1, context 2
    let (_tile, instance_pane) = h.app.add_view_pane_in_window(1, "singleton");
    h.app.router.push(context_b(2));

    let (_tmp, registry) = registry_with_on_launch("singleton", "focus_existing");
    let ctx1_root = h.app.router.active().root.clone();
    h.app.registries.set_view_for_test(&ctx1_root, registry);

    assert_eq!(h.app.active_window, 0);
    let caller_ctx = h.app.windows[0].context_id;
    let focused = focus_planted(&mut h, "singleton", caller_ctx);

    assert_eq!(
        focused,
        Some(instance_pane),
        "focus_existing must satisfy the launch by focusing the existing instance and \
         return that instance's real pane id (never a predicted spawn id)"
    );
    assert_eq!(
        h.app.active_window, 1,
        "must jump to the window that holds the existing instance"
    );
    assert!(
        h.app.windows[1].focused_pane.is_some(),
        "the existing instance's pane must be focused"
    );
    assert!(
        h.app
            .find_view_pane_by_type("singleton", None)
            .map(|(p, _)| p)
            == Some(instance_pane),
        "no second instance should have been spawned"
    );
}

/// `focus_existing_in_context`: relaunching in a context that has no instance
/// spawns there (resolver returns false = caller spawns); relaunching in a
/// context that already has one focuses it (resolver returns true).
#[test]
fn on_launch_focus_existing_in_context_is_per_context() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane(); // window 0, context 1

    // An instance living in context 2 must NOT satisfy a launch from context 1.
    h.app.windows.push(empty_window(2, 2)); // window index 1, context 2
    let _other = h.app.add_view_pane_in_window(1, "percontext");
    h.app.router.push(context_b(2));

    let (_tmp, registry) = registry_with_on_launch("percontext", "focus_existing_in_context");
    let ctx1_root = h.app.router.active().root.clone();
    h.app.registries.set_view_for_test(&ctx1_root, registry);

    let ctx1 = h.app.windows[0].context_id;
    assert!(
        focus_planted(&mut h, "percontext", ctx1).is_none(),
        "an instance in another context must not satisfy focus_existing_in_context — caller spawns"
    );
    assert_eq!(h.app.active_window, 0, "no cross-context jump should occur");

    // Now plant an instance in context 1 (window 0); the relaunch must focus it.
    let (_tile, same_ctx_pane) = h.app.add_view_pane_in_window(0, "percontext");
    assert_eq!(
        focus_planted(&mut h, "percontext", ctx1),
        Some(same_ctx_pane),
        "an instance in the caller's context must be focused and its real id returned"
    );
    assert_eq!(h.app.active_window, 0);
    assert_eq!(
        h.app
            .find_view_pane_by_type("percontext", Some(ctx1))
            .map(|(p, _)| p),
        Some(same_ctx_pane),
        "the in-context instance is the focus target"
    );
}

/// Regression: dedup identity is the pane's `manifest_id`, not its runtime
/// `type_id`. WASM panes all report `type_id() == "wasm"`, so a resolver that
/// matched on runtime type id would fail to focus an existing WASM instance
/// (and would spawn duplicates). Simulate the mismatch and confirm the lookup
/// still finds the instance by manifest id.
#[test]
fn on_launch_matches_by_manifest_id_not_runtime_type_id() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane(); // window 0, context 1

    // Instance whose runtime type_id is the generic "wasm" but whose manifest
    // identity is the real plugin id — as a WASM view pane is stored.
    let (_tile, wasm_pane) =
        h.app
            .add_view_pane_in_window_with_runtime_id(0, "wasm_singleton", "wasm");

    let (_tmp, registry) = registry_with_on_launch("wasm_singleton", "focus_existing");
    let ctx1_root = h.app.router.active().root.clone();
    h.app.registries.set_view_for_test(&ctx1_root, registry);

    assert_eq!(
        h.app
            .find_view_pane_by_type("wasm_singleton", None)
            .map(|(p, _)| p),
        Some(wasm_pane),
        "lookup must match the WASM instance by manifest id"
    );
    let ctx1 = h.app.windows[0].context_id;
    assert_eq!(
        focus_planted(&mut h, "wasm_singleton", ctx1),
        Some(wasm_pane),
        "focus_existing must focus the existing WASM instance (by real id) instead of spawning"
    );
}

/// Regression: an instance sitting behind an overlay is still deduped.
/// Overlay launches move the covered pane into the overlay plugin's
/// `overlay_replaced` (it leaves `win.panes`), so a naive top-level scan would
/// miss it and spawn a duplicate. `focus_existing` must find the buried
/// instance, pop the overlay to reveal it, and focus it.

#[test]
fn on_launch_always_new_never_dedups() {
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane(); // window 0, context 1
    let _existing = h.app.add_view_pane_in_window(0, "stacker");

    let (_tmp, registry) = registry_with_on_launch("stacker", "always_new");
    let ctx1_root = h.app.router.active().root.clone();
    h.app.registries.set_view_for_test(&ctx1_root, registry);

    let ctx1 = h.app.windows[0].context_id;
    assert!(
        h.app
            .resolve_on_launch_policy("stacker", ctx1, &[], None)
            .is_none(),
        "always_new must always let the caller spawn a fresh instance"
    );

    // A plugin with no [launch] on_launch at all defaults to always_new.
    let _unset = h.app.add_view_pane_in_window(0, "test");
    assert!(
        h.app
            .resolve_on_launch_policy("test", ctx1, &[], None)
            .is_none(),
        "an unset on_launch defaults to always_new (no dedup)"
    );
}

/// The split-mirror path duplicates the focused pane on purpose, so it must
/// bypass the on_launch dedup policy: mirror-splitting a `focus_existing`
/// (singleton) plugin spawns a SECOND instance instead of focusing the first and
/// silently no-oping. Without the bypass the policy would win and pane_count
/// would stay at 1.
#[test]
fn split_mirror_bypasses_on_launch_dedup() {
    let mut h = HostHarness::new();

    // Launch a builtin plugin into the empty context → one focused View pane.
    // (text-editor is a builtin, so it launches without an external process.)
    h.app
        .launch_view_by_id_with_layout("text-editor", None, &[], None)
        .expect("text-editor launch must succeed");
    assert_eq!(h.pane_count(), 1, "one instance after the first launch");

    // Make the plugin a singleton. The registry entry names the same id as the
    // builtin, so the dedup policy is now live for "text-editor".
    let (_tmp, registry) = registry_with_on_launch("text-editor", "focus_existing");
    let ctx1_root = h.app.router.active().root.clone();
    h.app.registries.set_view_for_test(&ctx1_root, registry);
    let ctx1_id = h.app.router.active().context_id;
    assert_eq!(
        h.app
            .registries
            .view_for_context(ctx1_id, &h.app.router)
            .on_launch_for("text-editor"),
        crate::app::registry::OnLaunchPolicy::FocusExisting,
        "policy must be active for the mirror to have something to bypass"
    );

    // Mirror-split must still produce a second instance despite the singleton
    // policy — the mirror uses the forced (dedup-bypassing) launch path.
    h.app
        .split_focused_mirror(crate::host::command::Placement::Right, crate::broker::pane_authority::GrantSource::DesktopInput);
    assert_eq!(
        h.pane_count(),
        2,
        "mirror-split of a focus_existing plugin must spawn a second instance, not dedup"
    );
}

// ── Assistant: one instance + conversation per context (stint 0538) ─────────

/// Count assistant panes across every window (top-level panes only — an
/// assistant used as an overlay still sits in `win.panes`).
fn assistant_pane_count(app: &PlexiApp) -> usize {
    app.windows
        .iter()
        .flat_map(|w| w.panes.values())
        .filter(|p| p.as_view().is_some_and(|a| a.manifest_id == "assistant"))
        .count()
}

/// Stint 2187: the Assistant splits right of the terminal it was opened from.
/// `overlay` would share that terminal's pane id, so it splits too; a tab is
/// made only when asked for.
#[test]
fn assistant_open_splits_right_unless_a_tab_is_asked_for() {
    use egui_tiles::{Container, LinearDir, Tile};

    let _channel = crate::config::set_test_channel("pr-0538");
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    for (configured, wants_tab) in [(None, false), (Some("overlay"), false), (Some("tab"), true)] {
        let mut h = HostHarness::new();
        let terminal = h.add_focused_terminal();
        h.app.config.views = configured.map(|placement| {
            let view = crate::config::ViewConfig {
                placement: Some(placement.to_string()),
            };
            [("assistant".to_string(), view)].into()
        });

        h.app.open_assistant_pane();

        let context_id = h.app.windows[0].context_id;
        let (assistant, _) = h
            .app
            .find_view_pane_by_type("assistant", Some(context_id))
            .expect("opened the Assistant");
        let tiles = &h.app.windows[0].tree.tiles;
        let tile = |pane| tiles.find_pane(&pane).expect("pane is in the tree");
        // Every pane sits in a tab strip of its own; a shared strip is a tab.
        let strip = |pane| tiles.parent_of(tile(pane)).expect("pane has a strip");
        if wants_tab {
            assert_eq!(strip(assistant), strip(terminal), "{configured:?}");
        } else {
            assert_ne!(strip(assistant), strip(terminal), "{configured:?}: a tab");
            let Some(Tile::Container(Container::Linear(split))) = tiles
                .parent_of(strip(terminal))
                .and_then(|id| tiles.get(id))
            else {
                panic!("{configured:?}: the terminal must be in a split");
            };
            assert_eq!(split.dir, LinearDir::Horizontal, "{configured:?}");
            let at = |pane| split.children.iter().position(|c| *c == strip(pane));
            assert_eq!(
                at(assistant),
                at(terminal).map(|i| i + 1),
                "{configured:?}: right of the terminal"
            );
        }

        let assistant_tile = tile(assistant);
        let terminal_tile = tile(terminal);
        h.app.set_window_focused_pane(0, terminal_tile);
        h.app.open_assistant_pane();
        assert_eq!(assistant_pane_count(&h.app), 1, "{configured:?}");
        assert_eq!(h.app.windows[0].focused_pane, Some(assistant_tile));
    }
}

/// A second open in the SAME window focuses the existing assistant instead of
/// spawning a duplicate.
#[test]
fn assistant_open_focuses_existing_in_same_window() {
    // Alpha-tier channel so the assistant feature gate passes.
    let _channel = crate::config::set_test_channel("pr-0538");
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane(); // window 0, context 1
    let (assistant_tile, assistant_pane) = h.app.add_view_pane_in_window(0, "assistant");

    h.app.open_assistant_pane();

    assert_eq!(
        assistant_pane_count(&h.app),
        1,
        "reopening in the same window must focus, never spawn a second assistant"
    );
    assert_eq!(h.app.active_window, 0);
    assert_eq!(
        h.app.windows[0].focused_pane,
        Some(assistant_tile),
        "the existing assistant pane must be focused"
    );
    assert_eq!(
        h.app
            .find_view_pane_by_type("assistant", Some(h.app.windows[0].context_id))
            .map(|(p, _)| p),
        Some(assistant_pane)
    );
}

/// Assistant open in window A of context X; opening from window B of the SAME
/// context focuses the instance in window A cross-window — no second instance.
#[test]
fn assistant_open_focuses_existing_across_windows_of_same_context() {
    let _channel = crate::config::set_test_channel("pr-0538");
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut h = HostHarness::new();
    let _pane_a = h.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    let (assistant_tile, assistant_pane) = h.app.add_view_pane_in_window(0, "assistant");

    // Window B of the same context, caller side.
    h.app.windows.push(empty_window(context_id, 2));
    let _other = h.app.add_view_pane_in_window(1, "test");
    h.app.active_window = 1;

    h.app.open_assistant_pane();

    assert_eq!(
        assistant_pane_count(&h.app),
        1,
        "an instance in another window of the same context must satisfy the open"
    );
    assert_eq!(
        h.app.active_window, 0,
        "focus must jump to the window holding the existing instance"
    );
    assert_eq!(h.app.windows[0].focused_pane, Some(assistant_tile));
    assert_eq!(
        h.app
            .find_view_pane_by_type("assistant", Some(context_id))
            .map(|(p, _)| p),
        Some(assistant_pane)
    );
}

#[test]
fn assistant_open_uses_caller_context_root_as_workspace() {
    let _channel = crate::config::set_test_channel("pr-0538");
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let root = tempfile::tempdir().expect("context root");
    let expected = root.path().to_path_buf();
    let mut h = HostHarness::new();
    let (caller_tile, _caller_pane) = h.app.add_test_pane();
    h.app.windows[0].focused_pane = Some(caller_tile);
    h.app.set_context_root(expected.clone(), None);

    h.app.open_assistant_pane();

    let actual = h.app.windows[0]
        .panes
        .values()
        .find_map(|pane| {
            pane.as_view()
                .filter(|app| app.manifest_id == "assistant")
                .map(|app| app.workspace_root.clone())
        })
        .expect("assistant pane");
    assert_eq!(actual, expected);
}

/// Assistant open in context X; opening from a window of context Y spawns a
/// SECOND distinct instance, and each context's store persists its own
/// conversation pointer.
#[test]
fn assistant_open_spawns_second_instance_in_other_context() {
    let _channel = crate::config::set_test_channel("pr-0538");
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    // Pin the workspace root to this repo checkout by planting the channel
    // marker dir the workspace resolver walks up to. The channel is unique to
    // this test and the dir is git-ignored (`.plexi-pr-*/`); nothing here may
    // ever touch $HOME.
    let cwd = std::env::current_dir().expect("cwd");
    let marker = cwd.join(".plexi-pr-0538");
    std::fs::create_dir_all(&marker).expect("create channel marker dir");
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(marker);
    let workspace_root =
        crate::config::active_workspace_root().expect("marker dir must make cwd a workspace root");
    assert_eq!(
        workspace_root, cwd,
        "workspace root must resolve to the repo checkout"
    );

    let mut h = HostHarness::new();
    let (pane_a_tile, _pane_a) = h.app.add_test_pane();
    let context_id = h.app.windows[0].context_id;
    h.app.windows[0].focused_pane = Some(pane_a_tile);

    // First open spawns in the harness context.
    h.app.open_assistant_pane();
    assert_eq!(assistant_pane_count(&h.app), 1);

    // A window of context 2, caller side.
    h.app.windows.push(empty_window(2, 2));
    let (pane_b_tile, _pane_b) = h.app.add_view_pane_in_window(1, "test");
    h.app.router.push(context_b(2));
    h.app.jump_to_context(1, 2, None);
    h.app.windows[1].focused_pane = Some(pane_b_tile);

    // Opening from context 2 must not focus the first context's instance — it
    // spawns a second one in the current window.
    h.app.open_assistant_pane();
    assert_eq!(
        assistant_pane_count(&h.app),
        2,
        "a different context must get its own assistant instance"
    );
    assert_eq!(h.app.active_window, 1, "no cross-context jump on spawn");
    assert!(
        h.app.windows[1]
            .panes
            .values()
            .any(|p| p.as_view().is_some_and(|a| a.manifest_id == "assistant")),
        "the second instance must live in the caller's window"
    );

    // Each context persisted its own conversation pointer in its store,
    // anchored at that context's root (stint 0651: the root is the anchor —
    // the cwd-walk workspace fallback is gone).
    let root_ctx1 = h
        .app
        .context_root_for(context_id)
        .expect("caller context root");
    let root_ctx2 = h.app.context_root_for(2).expect("context 2 root");
    let store_ctx1 = crate::assistant::store::AssistantStore::new(&root_ctx1, context_id);
    let store_ctx2 = crate::assistant::store::AssistantStore::new(&root_ctx2, 2);
    let conv1 = store_ctx1
        .active_conversation()
        .expect("context 1 persisted a conversation");
    let conv2 = store_ctx2
        .active_conversation()
        .expect("context 2 persisted a conversation");
    assert_ne!(
        conv1, conv2,
        "each context must persist (and resume) its own conversation"
    );
}

/// Stint 0735: every config entry point routes through
/// `open_config_in_editor`, which splits a Plexi text-editor pane on the
/// config file (template written when absent) and focuses — never duplicates —
/// an already-open config.
#[test]
fn open_config_in_editor_splits_and_dedups() {
    let mut h = HostHarness::new();
    let first = h.add_test_pane();
    let before = h.pane_count();

    let path = crate::config::ensure_config_file();
    assert!(path.exists(), "ensure_config_file must write the template");
    let on_disk = std::fs::read_to_string(&path).expect("template readable");

    h.app.open_config_in_editor(path.clone());
    assert_eq!(h.pane_count(), before + 1, "config opens in a new split");
    let editor = h
        .app
        .find_open_text_editor_pane_any_window(&path)
        .expect("a text-editor pane holds the config path");
    assert_ne!(editor, first);

    h.app.open_config_in_editor(path.clone());
    assert_eq!(
        h.pane_count(),
        before + 1,
        "second open focuses, not stacks"
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("config readable"),
        on_disk,
        "opening the editor must not rewrite the config"
    );
}

#[test]
fn conjoined_parent_reference_survives_workspace_restart() {
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let parent_context = h.app.router.active().context_id;
    let child_context = crate::testing::reserve_test_context_id();
    h.app
        .windows
        .push(same_workspace_window_right(child_context, 2));
    h.app.router.push(crate::host::context::Context {
        name: "Child".into(),
        root: h.workspace_root(),
        description: None,
        context_id: child_context,
        parent_id: Some(parent_context),
        depth: 1,
        parked: false,
    });
    let (_, child) = h.app.add_view_pane_in_window(1, "child");
    h.app.windows[1]
        .panes
        .get_mut(&child)
        .unwrap()
        .as_view_mut()
        .unwrap()
        .manifest_id = "agents".into();
    h.app.conjoined_contexts.insert(child_context, parent);
    let profile = h.profile_dir().to_path_buf();
    h.app.save_workspace_now();
    let restored = HostHarness::from_profile_dir(profile);
    assert_eq!(
        restored.app.conjoined_contexts.get(&child_context),
        Some(&parent)
    );
    assert!(restored.app.find_pane_in_any_window(parent).is_some());
    assert_eq!(
        restored
            .app
            .windows
            .iter()
            .find(|w| w.panes.contains_key(&parent))
            .unwrap()
            .context_id,
        parent_context
    );
}

/// Two panes on top, four below, built with the real split keys.
/// Returns (window tile tree's pane ids: top-left, top-right, bottom ×4).
fn two_over_four(h: &mut HostHarness) -> (u64, u64, Vec<u64>) {
    let top_left = h.add_focused_terminal();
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

/// A real pointer press and release at `pos`, one frame each.
fn pointer_click(h: &mut HostHarness, pos: egui::Pos2) {
    let screen = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(1280.0, 800.0),
    ));
    for pressed in [true, false] {
        h.frame(egui::RawInput {
            screen_rect: screen,
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        });
    }
    h.run_frames(1);
}

/// Stint 1481 (a): with the conjoined parent holding focus, a click inside
/// the zoomed child pane moves focus to it and keeps the zoom.
#[test]
fn click_in_a_zoomed_child_while_the_conjoined_parent_has_focus_keeps_the_zoom() {
    let mut h = HostHarness::new();
    let (parent, _, child) = conjoined_navigation_fixture(&mut h);
    h.app.add_view_pane_in_window(1, "second");
    h.run_frames(2);
    let child_tile = h.app.windows[1]
        .tree
        .tiles
        .find_pane(&child)
        .expect("child tile");
    h.app.windows[1].zoom_to(child_tile);
    h.app.conjoined_parent_focus = Some(parent);
    h.run_frames(2);
    assert_eq!(h.app.visual_owner_pane(), Some(parent), "precondition");
    let (_, parent_rect) = h.app.conjoined_parent_rect.expect("parent column painted");
    // The child side starts right of the parent column.
    let pos = egui::pos2(parent_rect.right() + 200.0, 400.0);
    pointer_click(&mut h, pos);
    assert_eq!(
        h.app.visual_owner_pane(),
        Some(child),
        "the click focuses the child"
    );
    assert_eq!(
        h.app.windows[1].zoomed_pane,
        h.app.windows[1].tree.tiles.find_pane(&child),
        "the click keeps the zoom on the child"
    );
    assert!(
        h.app.windows[1].zoomed_pane.is_some(),
        "the click keeps the zoom"
    );
}

#[test]
fn closing_a_conjoined_parent_pane_leaves_the_workspace_saveable() {
    let mut h = HostHarness::new();
    let (parent, _, _) = conjoined_navigation_fixture(&mut h);
    h.app.close_pane_by_id(parent);
    h.hidden_frame();
    assert!(h.app.save_workspace_now(), "closing the conjoined parent must leave the workspace saveable");
    crate::workspace::WorkspaceFile::load_from(h.profile_dir())
        .expect("workspace saved after the conjoined parent closed must validate");
}
