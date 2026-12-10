use super::*;

fn toggle_minimap(h: &mut HostHarness) {
    h.app
        .dispatch_host_action(crate::host::keys::Action::ToggleMinimap, &h.ctx);
}

fn minimap_child_context(h: &mut HostHarness) -> usize {
    let parent = h.app.router.active();
    let child = h
        .app
        .new_child_context(crate::pane_ops::ChildContextSpec::single_terminal(
            None,
            parent.name.to_string(),
            parent.root.clone(),
            true,
            false,
            None,
            crate::broker::pane_authority::GrantSource::DesktopInput,
        ))
        .expect("create a Portal-backed child context");
    h.app
        .router
        .position(|context| context.context_id == child.context_id)
        .unwrap()
}

#[test]
fn minimap_opt_in_startup_restore() {
    let _experiments = crate::release::set_test_experiments(&[]);
    let mut h = HostHarness::new();
    h.add_focused_terminal();
    h.app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    assert_eq!(h.app.windows.len(), 2);
    if !h.app.minimap_visible() {
        toggle_minimap(&mut h);
    }
    assert!(h.app.save_workspace_now());

    let restored = HostHarness::from_profile_dir(h.profile_dir());
    assert_eq!(restored.app.windows.len(), 2);
    assert!(
        !restored.app.minimap_visible(),
        "a fresh session starts hidden"
    );
}

#[test]
fn minimap_opt_in_new_window() {
    let _experiments = crate::release::set_test_experiments(&[]);
    let mut h = HostHarness::new();
    h.add_test_pane();
    h.app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    assert_eq!(h.app.windows.len(), 2);
    assert!(
        !h.app.minimap_visible(),
        "a new window keeps the default hidden"
    );

    toggle_minimap(&mut h);
    h.app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    assert!(
        h.app.minimap_visible(),
        "a new window keeps an explicit show"
    );
    toggle_minimap(&mut h);
    h.app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    assert!(
        !h.app.minimap_visible(),
        "a new window keeps an explicit hide"
    );
    assert_eq!(h.app.windows.len(), 4);
}

#[test]
fn minimap_opt_in_move_pane_to_new_window() {
    let _experiments = crate::release::set_test_experiments(&[]);
    let mut h = HostHarness::new();
    let moved = h.add_focused_terminal();
    assert!(h.app.move_focused_pane_to_row_boundary(true));
    assert_eq!(h.app.windows.len(), 2);
    assert_eq!(h.app.active_focused_pane_id(), Some(moved));
    assert!(
        !h.app.minimap_visible(),
        "moving a pane keeps the default hidden"
    );
    toggle_minimap(&mut h);
    assert!(h.app.move_focused_pane_to_row_boundary(false));
    assert!(
        h.app.minimap_visible(),
        "moving a pane keeps an explicit show"
    );
    toggle_minimap(&mut h);
    assert!(h.app.move_focused_pane_to_row_boundary(true));
    assert!(
        !h.app.minimap_visible(),
        "moving a pane keeps an explicit hide"
    );
}

#[test]
fn minimap_opt_in_context_switch() {
    let _experiments = crate::release::set_test_experiments(&[]);
    let mut h = HostHarness::new();
    let parent_pane = h.add_assistant_pane();
    h.focus_pane(parent_pane);
    let child = minimap_child_context(&mut h);
    let context = h.app.router.get(child);
    // Seed a second child window before visiting the context.
    h.app.windows.push(crate::host::context::Window {
        name: String::new(),
        path: context.root.clone(),
        tree: egui_tiles::Tree::empty("minimap-opt-in-child-second-window"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: h.app.next_window_id,
        context_id: context.context_id,
        tree_history: Default::default(),
    });
    h.app.next_window_id += 1;

    h.app.switch_workspace(child);
    assert!(
        !h.app.minimap_visible(),
        "first visit to a multi-window context starts hidden"
    );
    toggle_minimap(&mut h);
    h.app.switch_workspace(0);
    assert!(!h.app.minimap_visible());
    h.app.switch_workspace(child);
    assert!(h.app.minimap_visible());
    toggle_minimap(&mut h);
    h.app.switch_workspace(0);
    toggle_minimap(&mut h);
    h.app.switch_workspace(child);
    assert!(!h.app.minimap_visible());
    h.app.switch_workspace(0);
    assert!(h.app.minimap_visible());
}

#[test]
fn minimap_opt_in_portal_dissolve() {
    let _experiments = crate::release::set_test_experiments(&[]);
    let mut h = HostHarness::new();
    let pane = h.add_assistant_pane();
    h.focus_pane(pane);
    toggle_minimap(&mut h);
    toggle_minimap(&mut h);
    let child = minimap_child_context(&mut h);
    let child_id = h.app.router.get(child).context_id;
    h.app.switch_workspace(child);
    h.app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    assert_eq!(h.app.windows.len(), 3);

    h.app.dissolve_portal(child_id);
    assert_eq!(h.app.router.len(), 1);
    assert_eq!(h.app.windows.len(), 2);
    assert!(
        !h.app.minimap_visible(),
        "promoted windows keep the parent's explicit hide"
    );
}

#[test]
fn minimap_opt_in_close_window() {
    let _experiments = crate::release::set_test_experiments(&[]);
    let mut h = HostHarness::new();
    let pane = h.add_assistant_pane();
    h.focus_pane(pane);
    let child = minimap_child_context(&mut h);
    h.app.switch_workspace(child);
    h.app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    assert_eq!(h.app.windows.len(), 3);
    let background_window = h.app.active_window;
    if !h.app.minimap_visible() {
        toggle_minimap(&mut h);
    }
    toggle_minimap(&mut h);
    h.app.switch_workspace(0);
    toggle_minimap(&mut h);
    assert!(h.app.minimap_visible());

    h.app.delete_window(background_window);
    assert_eq!(h.app.windows.len(), 2);
    assert!(
        h.app.minimap_visible(),
        "closing a background window keeps the active choice"
    );
    h.app.switch_workspace(child);
    assert!(
        !h.app.minimap_visible(),
        "closing a background window keeps its context's choice"
    );

    h.app.delete_window(h.app.active_window);
    assert_eq!(h.app.router.len(), 1);
    assert!(
        h.app.minimap_visible(),
        "closing the last child window restores the parent's choice"
    );
}

#[test]
fn minimap_shortcut_without_experiments_toggles_bottom_right() {
    let _experiments = crate::release::set_test_experiments(&[]);
    let mut h = HostHarness::new();
    h.add_test_pane();
    h.run_frames(2);
    let modifiers = egui::Modifiers {
        shift: true,
        ..egui::Modifiers::COMMAND
    };
    let press = || egui::Event::Key {
        key: egui::Key::M,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    frame_with_events(&mut h, vec![press()]);
    assert!(
        h.app.minimap_visible(),
        "shortcut must show minimap without experiments"
    );
    let rect = crate::render::minimap::minimap_panel_rect(
        &h.ctx,
        h.ctx.content_rect(),
        &h.app.windows,
        h.app.router.active().context_id,
        &h.app.router.active().name.to_string(),
    )
    .unwrap();
    let screen = h.ctx.content_rect();
    assert!(rect.right() <= screen.right() && rect.bottom() <= screen.bottom());
    assert!(
        rect.center().x > screen.center().x && rect.center().y > screen.center().y,
        "minimap must be bottom-right: {rect:?}"
    );
    frame_with_events(
        &mut h,
        vec![egui::Event::Key {
            key: egui::Key::M,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers,
        }],
    );
    frame_with_events(&mut h, vec![press()]);
    assert!(!h.app.minimap_visible(), "shortcut must hide minimap");
}
