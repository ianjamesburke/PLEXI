use super::*;
use crate::host::keys::Direction;
use plexi_host_model::model::PaneId;

const COLUMNS: usize = 5;

fn five_terminal_columns(h: &mut HostHarness) -> Vec<PaneId> {
    let mut terminals = vec![h.add_focused_terminal()];
    for _ in 1..COLUMNS {
        terminals.push(
            h.app
                .split_focused(false, None, false, false, None)
                .expect("split must create another terminal column"),
        );
    }
    let ctx_id = h.app.router.active().context_id;
    h.app
        .set_context_columns(ctx_id, terminals.iter().map(|t| vec![*t]).collect());
    h.app
        .focus_pane_in_strip(*terminals.last().expect("terminals"));
    h.run_frames(6);
    terminals
}

#[test]
fn boundary_swap_moves_stacked_pane_to_row_end() {
    for (direction, end) in [(Direction::Up, false), (Direction::Down, true)] {
        let mut h = HostHarness::new();
        let top = h.add_test_pane();
        h.focus_pane(top);
        let bottom = h
            .app
            .split_focused(true, None, false, false, None)
            .expect("split");
        assert_eq!(h.app.windows[0].panes.len(), 2);
        h.run_frames(3);
        let pane = if end { bottom } else { top };
        assert!(h.app.focus_pane_in_strip(pane));
        h.run_frames(2);
        let focused = h.app.windows[h.app.active_window]
            .focused_pane
            .expect("focus");
        assert!(
            h.app.windows[h.app.active_window]
                .find_pane_in_direction_from(focused, direction)
                .is_none(),
            "fixture must be at {direction:?} boundary"
        );
        h.app.swap_pane_action(direction);
        h.run_frames(2);
        let moved = h
            .app
            .windows
            .iter()
            .find(|w| w.panes.contains_key(&pane))
            .expect("moved pane");
        let other = h
            .app
            .windows
            .iter()
            .find(|w| w.panes.contains_key(&if end { top } else { bottom }))
            .expect("remaining pane");
        assert_ne!(
            moved.window_id, other.window_id,
            "{direction:?} must create a window"
        );
        assert_eq!(moved.grid_x < other.grid_x, !end);
        let strip = h.app.strip_for_context(moved.context_id);
        assert_eq!(strip.focused_pane, Some(pane));
        assert_eq!(strip.columns[if end { 1 } else { 0 }].panes, vec![pane]);
    }
}

#[test]
fn boundary_swap_strip_horizontal_stays_in_place() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(3);
    let context = h.app.router.active().context_id;
    assert!(h.app.host.strip(context).unwrap().contains_pane(pane));
    h.app.swap_pane_action(Direction::Left);
    assert_eq!(h.app.windows.len(), 1);
    assert_eq!(h.app.active_focused_pane_id(), Some(pane));
}

#[test]
fn swap_pane_uses_geometric_neighbors_and_keeps_focus() {
    let mut h = HostHarness::new();
    let panes = five_terminal_columns(&mut h);
    let context_id = h.app.router.active().context_id;
    assert!(h.app.focus_pane_in_strip(panes[2]));
    assert!(matches!(
        h.app.swap_pane(Direction::Left),
        crate::pane_ops::SwapResult::Swapped { .. }
    ));
    let strip = h.app.strip_for_context(context_id);
    assert_eq!(strip.find_column_for_pane(panes[2]), Some(1));
    assert_eq!(strip.find_column_for_pane(panes[1]), Some(2));
    assert_eq!(h.app.active_focused_pane_id(), Some(panes[2]));
    assert!(matches!(
        h.app.swap_pane(Direction::Right),
        crate::pane_ops::SwapResult::Swapped { .. }
    ));
    assert_eq!(
        h.app
            .strip_for_context(context_id)
            .find_column_for_pane(panes[2]),
        Some(2)
    );
    assert_eq!(h.app.active_focused_pane_id(), Some(panes[2]));
    h.run_frames(2);
    h.terminal_backend(panes[2]).enable_input_tap();
    h.terminal_backend(panes[1]).enable_input_tap();
    super::type_x_through_raw_input(&mut h);
    assert_eq!(h.terminal_backend(panes[2]).take_input_tap(), b"x");
    assert!(h.terminal_backend(panes[1]).take_input_tap().is_empty());
}

#[test]
fn swap_pane_stacked_neighbor_and_boundaries() {
    let mut h = HostHarness::new();
    let panes = five_terminal_columns(&mut h);
    let context_id = h.app.router.active().context_id;
    h.app.set_context_columns(
        context_id,
        vec![
            vec![panes[0]],
            vec![panes[1], panes[2]],
            vec![panes[3]],
            vec![panes[4]],
        ],
    );
    h.app.focus_pane_in_strip(panes[2]);
    h.run_frames(2);
    assert!(matches!(
        h.app.swap_pane(Direction::Left),
        crate::pane_ops::SwapResult::Swapped { .. }
    ));
    let strip = h.app.strip_for_context(context_id);
    assert_eq!(strip.columns[0].panes, vec![panes[2]]);
    assert_eq!(strip.columns[1].panes, vec![panes[1], panes[0]]);
    assert_eq!(h.app.active_focused_pane_id(), Some(panes[2]));
    assert!(matches!(
        h.app.swap_pane(Direction::Left),
        crate::pane_ops::SwapResult::AtBoundary
    ));
    h.app.focus_pane_in_strip(panes[1]);
    assert!(matches!(
        h.app.swap_pane(Direction::Up),
        crate::pane_ops::SwapResult::AtBoundary
    ));
    h.app.focus_pane_in_strip(panes[2]);
    assert!(h.app.navigate_columns_strip(Direction::Right));
    let strip = h.app.strip_for_context(context_id);
    assert_eq!(strip.columns[0].panes, vec![panes[2]]);
    assert_eq!(strip.columns[1].panes, vec![panes[1], panes[0]]);
}

#[test]
fn close_tile_keeps_background_focus_and_reveals_active_successor() {
    let mut h = HostHarness::new();
    let panes = five_terminal_columns(&mut h);
    let ctx_id = h.app.router.active().context_id;
    h.app.focus_pane_in_strip(panes[3]);
    let background = h.app.windows[0].tree.tiles.find_pane(&panes[0]).unwrap();
    h.app.close_tile(0, background);
    assert_eq!(h.app.active_focused_pane_id(), Some(panes[3]));
    assert_eq!(h.app.strip_for_context(ctx_id).focused_pane, Some(panes[3]));
    let active = h.app.windows[0].tree.tiles.find_pane(&panes[3]).unwrap();
    h.app.close_tile(0, active);
    let target = h.app.active_focused_pane_id().expect("live successor");
    assert_ne!(target, panes[3]);
    assert!(h.app.windows[0].panes.contains_key(&target));
    assert_eq!(h.app.strip_for_context(ctx_id).focused_pane, Some(target));
    h.run_frames(2);
    h.terminal_backend(target).enable_input_tap();
    super::type_x_through_raw_input(&mut h);
    assert_eq!(h.terminal_backend(target).take_input_tap(), b"x");
}

#[test]
fn stale_split_swap_and_close_leave_layout_unchanged() {
    let mut h = HostHarness::new();
    let panes = five_terminal_columns(&mut h);
    let ctx_id = h.app.router.active().context_id;
    h.app.focus_pane_in_strip(panes[2]);
    let tile = h.app.windows[0].tree.tiles.find_pane(&panes[2]).unwrap();
    let removed = h.app.windows[0].take_pane(panes[2]).unwrap();
    let strip = h.app.host.strip(ctx_id).cloned();
    let pane_ids: std::collections::BTreeSet<_> = h.app.windows[0].panes.keys().copied().collect();
    let tree_count = h.app.windows[0].tree.tiles.len();
    assert!(h
        .app
        .split_focused(false, None, false, false, None)
        .is_none());
    assert!(matches!(
        h.app.swap_pane(Direction::Left),
        crate::pane_ops::SwapResult::NoFocus
    ));
    h.app.close_tile(0, tile);
    h.app.close_pane_by_id(panes[2]);
    assert_eq!(h.app.host.strip(ctx_id), strip.as_ref());
    assert_eq!(
        h.app.windows[0]
            .panes
            .keys()
            .copied()
            .collect::<std::collections::BTreeSet<_>>(),
        pane_ids
    );
    assert_eq!(h.app.windows[0].tree.tiles.len(), tree_count);
    assert_eq!(h.app.windows[0].focused_pane, Some(tile));
    h.app.windows[0].panes.insert(panes[2], removed).unwrap();
}

#[test]
fn slow_shell_paints_stable_placeholder_chrome_and_preserves_geometry() {
    let mut h = HostHarness::new();
    let view_pane = h.add_test_pane();
    h.focus_pane(view_pane);
    h.run_frames(1);

    let ctx_idx = h.app.active_window;
    h.app.router.get_mut(ctx_idx).name = crate::host::context::ContextName::custom("alpha-cleanup");

    // Split focused to create a new terminal pane.
    // Before shell integration arrives, the shell is starting up (slow-shell scenario).
    let new_pane_id = h
        .app
        .split_focused(true, None, false, false, None)
        .expect("split_focused should succeed");

    // Run exactly 1 frame — first paint of the new terminal before any shell title arrives.
    h.run_frames(1);

    // 1. Verify stable chrome on first frame
    let layout_frame1 =
        crate::render::terminal_pane::last_rendered_tab_bar_layout(&h.app.ctx, new_pane_id)
            .expect("first frame must render stable pane chrome / tab bar layout");
    assert_eq!(
        layout_frame1.elided_label.as_deref(),
        Some("alpha-cleanup"),
        "first frame must paint context-derived placeholder title in chrome"
    );
    let label_rect_frame1 = layout_frame1
        .label_rect
        .expect("label rect must exist on frame 1");

    // Verify provenance icon exists on first frame
    let prov_rect_frame1 = h
        .app
        .ctx
        .data(|d| d.get_temp::<egui::Rect>(egui::Id::new(("provenance_icon_rect", new_pane_id))))
        .expect("provenance icon rect must exist on first frame");

    // Verify correct input ownership on first frame
    assert_eq!(
        h.app.input_owner(&h.app.ctx),
        crate::app::input_owner::InputOwner::Pane(new_pane_id),
        "new terminal must have input ownership on first frame"
    );

    // Capture screenshot of first paint with slow shell
    let tmp_dir = std::env::temp_dir();
    let png_path = tmp_dir.join("slow_shell_stable_chrome.png");
    h.render_png(&png_path).expect("render_png must succeed");
    assert!(png_path.exists(), "PNG screenshot must be written to disk");

    // 2. Deliver delayed shell integration metadata (OSC 2 Title)
    h.app
        .pty_event_tx
        .send((
            new_pane_id,
            egui_term::PtyEvent::Title("zsh — ~/work".to_string()),
        ))
        .expect("send delayed shell title");
    h.run_frames(1);

    // Verify title updated
    let layout_frame2 =
        crate::render::terminal_pane::last_rendered_tab_bar_layout(&h.app.ctx, new_pane_id)
            .expect("chrome layout must persist after delayed metadata arrives");
    assert_eq!(
        layout_frame2.elided_label.as_deref(),
        Some("zsh — ~/work"),
        "delayed metadata must replace title without error"
    );

    // Verify NO layout movement / geometry change
    let prov_rect_frame2 = h
        .app
        .ctx
        .data(|d| d.get_temp::<egui::Rect>(egui::Id::new(("provenance_icon_rect", new_pane_id))))
        .expect("provenance icon rect must exist after title update");
    assert_eq!(
        prov_rect_frame1, prov_rect_frame2,
        "provenance icon position must remain identical across shell integration update"
    );

    let label_rect_frame2 = layout_frame2
        .label_rect
        .expect("label rect must exist on frame 2");
    assert_eq!(
        label_rect_frame1.center().y, label_rect_frame2.center().y,
        "chrome header baseline/center must remain identical across shell integration update (zero layout movement)"
    );
}

#[test]
fn terminal_spawn_failure_leaves_no_ghost_pane() {
    let mut h = HostHarness::new();
    let existing_pane = h.add_test_pane();
    let context_id = h.app.router.active().context_id;
    h.app
        .set_context_columns(context_id, vec![vec![existing_pane]]);
    h.app.focus_pane_in_strip(existing_pane);
    h.run_frames(1);

    let window = &h.app.windows[0];
    let initial_panes: std::collections::BTreeSet<_> = window.panes.keys().copied().collect();
    let initial_tree_panes: std::collections::BTreeSet<_> = window
        .tree
        .tiles
        .iter()
        .filter_map(|(_, tile)| match tile {
            egui_tiles::Tile::Pane(pane_id) => Some(*pane_id),
            _ => None,
        })
        .collect();
    let initial_tile_count = window.tree.tiles.len();
    let initial_focus = window.focused_pane;
    let initial_strip = h.app.host.strip(context_id).cloned();

    // `split_focused` is the production terminal-creation path. Force its
    // real `TerminalPane::new` call to fail without sharing a process env
    // mutation with concurrent tests.
    let _shell_override = crate::host::shell::set_test_shell_override(
        "/nonexistent/plexi-test-shell-that-cannot-spawn",
    );
    crate::host::event_log::test_capture_events();
    for vertical in [false, true] {
        assert!(
            h.app
                .split_focused(vertical, None, false, false, None)
                .is_none(),
            "the real split path must report terminal spawn failure"
        );
    }
    let anchor = h.app.focused_tab_anchor(0);
    let context_id = h.app.windows[0].context_id;
    let launch = h
        .app
        .test_terminal_launch(context_id, Some(h.workspace_root()), None);
    let _ = h.app.new_tab(0, anchor, launch);
    let events = crate::host::event_log::test_take_events();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, crate::host::event_log::HostEvent::PaneSplit { .. })),
        "failed spawn must not emit PaneSplit"
    );

    let window = &h.app.windows[0];
    let final_panes: std::collections::BTreeSet<_> = window.panes.keys().copied().collect();
    let final_tree_panes: std::collections::BTreeSet<_> = window
        .tree
        .tiles
        .iter()
        .filter_map(|(_, tile)| match tile {
            egui_tiles::Tile::Pane(pane_id) => Some(*pane_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        final_panes, initial_panes,
        "failed split must not add a pane"
    );
    assert_eq!(
        final_tree_panes, initial_tree_panes,
        "failed split must not add a ghost pane tile"
    );
    assert_eq!(
        window.tree.tiles.len(),
        initial_tile_count,
        "failed split must leave the tile tree unchanged"
    );
    assert_eq!(
        window.focused_pane, initial_focus,
        "failed split must retain focus on the existing pane"
    );
    assert_eq!(
        h.app.host.strip(context_id),
        initial_strip.as_ref(),
        "failed split must leave the authoritative strip unchanged"
    );
    drop(_shell_override);
    crate::host::event_log::test_capture_events();
    let created = h
        .app
        .split_focused(false, None, false, false, None)
        .expect("control spawn succeeds");
    assert!(crate::host::event_log::test_take_events().iter().any(|event| matches!(event, crate::host::event_log::HostEvent::PaneSplit { pane_id, .. } if *pane_id == created)), "capture must observe a successful split event");
}
