use super::*;

#[test]
fn discovered_app_palette_row_launches_the_invoking_panes_workspace_app() {
    use crate::app::registry::RegistrySource;
    use crate::host::pane::PaneOrigin;

    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let workspace = tempfile::tempdir().unwrap();
    let scope = workspace.path().canonicalize().unwrap();
    let id = "palette-local-app";
    let plugin = crate::app::registry::workspace_plugins_dir(&scope).join(id);
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("manifest.toml"),
        r#"schema_version = 2
[plugin]
id = "palette-local-app"
name = "Scoped Palette App"
version = "0.1.0"
[runtime]
kind = "python"
entry = "main.py"
[launch]
placement = "split_right"
[[contributes.views]]
id = "palette-local-app.main"
default = true
"#,
    )
    .unwrap();
    let entry = plugin.join("main.py");
    std::fs::write(&entry, "print('palette fixture')\n").unwrap();
    crate::host::plugin_admission::trust_workspace_plugins_for_test(&scope);
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .as_view_mut()
        .unwrap()
        .workspace_root = scope.clone();
    assert_ne!(h.app.router.active().root, scope);

    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    h.app
        .apply_palette_command(PickerCommand::QueryEdited(id.into()));
    h.app.refresh_command_palette();
    let key = RowKey::new(COMMANDS_SOURCE, "view/palette-local-app");
    let answer = h.app.palette_answer.as_ref().unwrap();
    assert_eq!(
        answer.targets[&key],
        PaletteTarget::Command(CommandRowId::Command(PaletteCommand::LaunchApp(
            id.into(),
            RegistrySource::LocalPlugin,
        ))),
    );
    h.app
        .apply_palette_command(PickerCommand::Accept(None, Default::default()));
    let launched = h.app.windows[0]
        .panes
        .values()
        .filter_map(|pane| pane.as_view())
        .find(|view| view.manifest_id == id)
        .expect("workspace app should open in the invoking window");
    assert_eq!(launched.workspace_root, scope);
    assert!(
        matches!(launched.runtime.origin(), PaneOrigin::Guest(origin) if origin.entry() == entry)
    );
}

/// Stint 1893: the shipped To-do plugin opens beside the focused pane. The
/// palette's `view/todo` row launches by id, so the manifest's own
/// `[launch] placement` is the only thing that keeps it from covering the
/// pane the person is working in.
#[test]
fn todo_palette_row_opens_beside_the_focused_pane() {
    use crate::app::registry::RegistrySource;

    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    // The bundled copy, installed in the isolated profile as the installer does.
    let plugins = crate::config::config_dir().join("plugins");
    crate::cli::install_host::test_support::extract_bundled("todo", &plugins);
    h.app.registries = crate::app::registry_views::RegistryViews::new_with_global(&plugins);

    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    h.app
        .apply_palette_command(PickerCommand::QueryEdited("todo".into()));
    h.app.refresh_command_palette();
    let key = RowKey::new(COMMANDS_SOURCE, "view/todo");
    let answer = h.app.palette_answer.as_ref().unwrap();
    assert_eq!(
        answer.targets[&key],
        PaletteTarget::Command(CommandRowId::Command(PaletteCommand::LaunchApp(
            "todo".into(),
            RegistrySource::Global,
        ))),
    );
    h.app
        .apply_palette_command(PickerCommand::Accept(None, Default::default()));

    let window = &h.app.windows[0];
    let todo = window
        .panes
        .iter()
        .find(|(_, pane)| {
            pane.as_view()
                .is_some_and(|view| view.manifest_id == "todo")
        })
        .map(|(id, _)| *id)
        .expect("To-do should open");
    assert_ne!(todo, pane, "To-do must not reuse the focused pane's id");
    assert!(
        window.panes[&todo]
            .as_view()
            .is_some_and(|view| view.overlay_replaced.is_none()),
        "To-do covered a pane instead of opening beside it"
    );
    assert!(
        window.tree.tiles.find_pane(&pane).is_some()
            && window.tree.tiles.find_pane(&todo).is_some(),
        "both the original pane and To-do must be in the layout"
    );
}

pub(super) fn test_window(
    context_id: u64,
    window_id: u64,
    grid_x: u32,
    grid_y: u32,
    panes_spec: &[u64],
    focused_idx: usize,
) -> crate::host::context::Window {
    let mut panes = std::collections::HashMap::new();
    let mut tiles = egui_tiles::Tiles::default();
    let mut tile_ids = Vec::new();
    for &pane_id in panes_spec {
        panes.insert(pane_id, test_pane(pane_id));
        tile_ids.push(tiles.insert_pane(pane_id));
    }
    let focused_pane = tile_ids.get(focused_idx).copied();
    let root = match tile_ids.as_slice() {
        [only] => *only,
        _ => tiles.insert_horizontal_tile(tile_ids),
    };
    let tree = egui_tiles::Tree::new("test", root, tiles);
    crate::host::context::Window {
        name: "test".to_string(),
        path: std::path::PathBuf::from("/tmp"),
        tree,
        panes: panes.into(),
        focused_pane,
        zoomed_pane: None,
        grid_x,
        grid_y,
        window_id,
        context_id,
        tree_history: Default::default(),
    }
}

/// An view pane carrying hook-reported agent state.
fn test_agent_pane(
    id: u64,
    pane_name: &str,
    agent: &str,
    state: plexi_protocol::AgentState,
    detail: Option<&str>,
) -> Pane {
    use crate::app::permissions::PluginPermissions;
    use crate::host::pane::{ViewPane, ViewRuntime};

    Pane::View(Box::new(ViewPane {
        incarnation: Default::default(),
        pip_status: None,
        id,
        runtime: ViewRuntime::Builtin(Box::new(crate::file_browser::FileBrowserView::new(
            std::env::temp_dir(),
        ))),
        workspace_root: std::env::temp_dir(),
        permissions: PluginPermissions::builtin(),
        manifest_id: "terminal".to_string(),
        name: pane_name.to_string(),
        pane_group: None,
        linked_pane_id: None,
        overlay_replaced: None,
        agent: Some(plexi_protocol::PaneAgentState {
            pane_id: id,
            state,
            agent: agent.to_string(),
            detail: detail.map(str::to_string),
            session_id: None,
        }),
        slots: std::collections::HashMap::new(),
        semantic_state: Default::default(),
    }))
}

/// A window built from explicit panes, so a test can mix agent-bearing and
/// plain panes in one tree.
fn window_of(
    context_id: u64,
    window_id: u64,
    panes_spec: Vec<(u64, Pane)>,
    focused_idx: usize,
) -> crate::host::context::Window {
    let mut panes = std::collections::HashMap::new();
    let mut tiles = egui_tiles::Tiles::default();
    let mut tile_ids = Vec::new();
    for (pane_id, pane) in panes_spec {
        panes.insert(pane_id, pane);
        tile_ids.push(tiles.insert_pane(pane_id));
    }
    let focused_pane = tile_ids.get(focused_idx).copied();
    let root = match tile_ids.as_slice() {
        [only] => *only,
        _ => tiles.insert_horizontal_tile(tile_ids),
    };
    crate::host::context::Window {
        name: "test".to_string(),
        path: std::path::PathBuf::from("/tmp"),
        tree: egui_tiles::Tree::new("test", root, tiles),
        panes: panes.into(),
        focused_pane,
        zoomed_pane: None,
        grid_x: 0,
        grid_y: 0,
        window_id,
        context_id,
        tree_history: Default::default(),
    }
}

#[test]
fn agent_jump_switches_window_context_and_focused_pane_together() {
    use crate::testing::HostHarness;
    use plexi_protocol::AgentState;

    let mut h = HostHarness::new();
    let target = window_of(
        7,
        70,
        vec![(
            10,
            test_agent_pane(10, "claude", "claude-code", AgentState::Working, None),
        )],
        0,
    );
    h.app.windows.push(target);
    h.app.router.push(crate::host::context::Context {
        name: "squad-alpha".to_string().into(),
        root: std::env::temp_dir(),
        description: None,
        context_id: 7,
        parent_id: None,
        depth: 0,
        parked: true,
    });

    h.app.focus_palette_target(PaletteFocusTarget {
        context_id: 7,
        window_id: 70,
        pane_id: Some(10),
    });

    assert_eq!(h.app.active_window, 1);
    assert_eq!(h.app.windows[h.app.active_window].context_id, 7);
    assert_eq!(h.app.router.active().context_id, 7);
    let focused = h.app.windows[1]
        .focused_pane
        .and_then(|tile| h.app.windows[1].tree.tiles.get(tile));
    assert!(matches!(focused, Some(egui_tiles::Tile::Pane(10))));
    assert_eq!(h.app.context_active_window.get(&7), Some(&70));
    assert!(
        !h.app.router.get(1).parked,
        "agent selection restores parked work"
    );
}

#[test]
fn palette_jump_unparks_and_focuses_a_parked_context_pane() {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    let target = test_window(7, 70, 1, 0, &[10, 11], 0);
    h.app.windows.push(target);
    h.app.router.push(crate::host::context::Context {
        name: "parked-alpha".to_string().into(),
        root: std::env::temp_dir(),
        description: None,
        context_id: 7,
        parent_id: None,
        depth: 0,
        parked: true,
    });

    h.app.focus_palette_target(PaletteFocusTarget {
        context_id: 7,
        window_id: 70,
        pane_id: Some(11),
    });

    assert!(
        !h.app.router.get(1).parked,
        "selection restores the context"
    );
    assert_eq!(h.app.router.active().context_id, 7);
    assert_eq!(h.app.active_window, 1);
    let focused = h.app.windows[1]
        .focused_pane
        .and_then(|tile| h.app.windows[1].tree.tiles.get(tile));
    assert!(matches!(focused, Some(egui_tiles::Tile::Pane(11))));
}

/// Stint 1230: focusing a palette row for a pane in an inactive tab
/// activates that tab, so the tab bar shows the focused pane.
#[test]
fn palette_focus_target_activates_the_target_tab() {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    let mut target = test_window(7, 70, 1, 0, &[10, 11], 0);
    let old_root = target.tree.root.expect("test window root");
    target.tree.tiles.remove(old_root);
    let ten = target.tree.tiles.find_pane(&10).expect("pane 10 tile");
    let eleven = target.tree.tiles.find_pane(&11).expect("pane 11 tile");
    let tabs = target.tree.tiles.insert_tab_tile(vec![ten, eleven]);
    if let Some(egui_tiles::Tile::Container(egui_tiles::Container::Tabs(container))) =
        target.tree.tiles.get_mut(tabs)
    {
        container.set_active(ten);
    }
    target.tree.root = Some(tabs);
    target.focused_pane = Some(ten);
    h.app.windows.push(target);
    h.app.router.push(crate::host::context::Context {
        name: "tabbed".to_string().into(),
        root: crate::testing::scratch_context_root("palette-tabbed"),
        description: None,
        context_id: 7,
        parent_id: None,
        depth: 0,
        parked: false,
    });

    h.app.focus_palette_target(PaletteFocusTarget {
        context_id: 7,
        window_id: 70,
        pane_id: Some(11),
    });

    let window = &h.app.windows[1];
    assert_eq!(window.focused_pane, Some(eleven));
    let Some(egui_tiles::Tile::Container(egui_tiles::Container::Tabs(container))) =
        window.tree.tiles.get(tabs)
    else {
        panic!("tab group survives the focus change");
    };
    assert_eq!(
        container.active,
        Some(eleven),
        "the tab bar must show the pane the palette focused"
    );
}

#[test]
fn every_registered_palette_host_command_reaches_shared_dispatcher() {
    let mut h = crate::testing::HostHarness::new();
    let expected: Vec<_> = palette_commands()
        .map(|entry| entry.command.clone())
        .collect();
    assert!(!expected.is_empty());
    crate::app::HOST_ACTION_PROBE.with(|probe| *probe.borrow_mut() = Some(Vec::new()));
    for action in &expected {
        h.app.run_palette_command(action.clone());
    }
    let actual = crate::app::HOST_ACTION_PROBE.with(|probe| probe.borrow_mut().take().unwrap());
    assert_eq!(actual, expected);
}

fn scale_shortcut(h: &mut crate::testing::HostHarness, key: egui::Key) {
    h.press_key(key, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT);
}

fn palette_action(h: &mut crate::testing::HostHarness, action: crate::host::keys::Action) {
    h.app.run_palette_command(action);
}

#[test]
fn palette_reset_ui_scale_matches_shortcut() {
    use crate::host::keys::Action;
    let mut h = crate::testing::HostHarness::new();
    scale_shortcut(&mut h, egui::Key::Equals);
    assert!(h.app.ui_scale > 1.0);
    palette_action(&mut h, Action::UiScaleReset);
    assert_eq!(h.app.ui_scale, 1.0);
    palette_action(&mut h, Action::UiScaleUp);
    assert!(h.app.ui_scale > 1.0);
    scale_shortcut(&mut h, egui::Key::Num0);
    assert_eq!(h.app.ui_scale, 1.0);
    palette_action(&mut h, Action::UiScaleUp);
    palette_action(&mut h, Action::UiScaleReset);
    assert_eq!(h.app.ui_scale, 1.0);
}

#[test]
fn palette_increase_ui_scale_matches_shortcut() {
    use crate::host::keys::Action;
    let mut h = crate::testing::HostHarness::new();
    scale_shortcut(&mut h, egui::Key::Equals);
    let expected = h.app.ui_scale;
    scale_shortcut(&mut h, egui::Key::Num0);
    palette_action(&mut h, Action::UiScaleUp);
    assert_eq!(h.app.ui_scale, expected);
}

#[test]
fn palette_decrease_ui_scale_matches_shortcut() {
    use crate::host::keys::Action;
    let mut h = crate::testing::HostHarness::new();
    scale_shortcut(&mut h, egui::Key::Minus);
    let expected = h.app.ui_scale;
    scale_shortcut(&mut h, egui::Key::Num0);
    palette_action(&mut h, Action::UiScaleDown);
    assert_eq!(h.app.ui_scale, expected);
}

#[test]
fn palette_text_size_commands_match_shortcuts() {
    use crate::host::keys::Action;
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane).run_frames(2);
    fn font(h: &crate::testing::HostHarness, pane: u64) -> f32 {
        let crate::host::pane::Pane::View(app) = &h.app.windows[0].panes[&pane] else {
            panic!("expected view pane")
        };
        let crate::host::pane::ViewRuntime::Builtin(b) = &app.runtime else {
            panic!("expected builtin")
        };
        b.font_size().unwrap()
    }
    let initial = font(&h, pane);
    h.press_key(egui::Key::Equals, egui::Modifiers::COMMAND);
    let increased = font(&h, pane);
    assert_eq!(increased, initial + 1.0);
    palette_action(&mut h, Action::ResetPaneFontSize);
    assert_eq!(font(&h, pane), initial);
    palette_action(&mut h, Action::IncreasePaneFontSize);
    assert_eq!(font(&h, pane), increased);
    h.press_key(egui::Key::Minus, egui::Modifiers::COMMAND);
    let decreased = font(&h, pane);
    palette_action(&mut h, Action::DecreasePaneFontSize);
    assert_eq!(font(&h, pane), decreased - 1.0);
    h.press_key(
        egui::Key::Num0,
        egui::Modifiers::COMMAND | egui::Modifiers::ALT,
    );
    assert_eq!(font(&h, pane), initial);
}

/// Open the palette, type `query`, and press Enter through the real
/// frame path so the open-palette selection code runs end to end.
fn run_open_palette(h: &mut crate::testing::HostHarness, query: &str) {
    h.app.open_command_palette(query);
    h.run_frames(3);
    assert!(
        h.app.command_palette_open(),
        "palette must stay open for {query:?}"
    );
    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
}

#[test]
fn open_palette_reset_ui_scale_row_restores_scale() {
    let mut h = crate::testing::HostHarness::new();
    scale_shortcut(&mut h, egui::Key::Equals);
    scale_shortcut(&mut h, egui::Key::Equals);
    assert!(h.app.ui_scale > 1.0);
    h.app.ui_scale_persist_at = None;
    run_open_palette(&mut h, "reset ui scale");
    assert_eq!(h.app.ui_scale, 1.0);
    assert!(!h.app.command_palette_open());
    assert!(
        h.app.ui_scale_persist_at.is_some(),
        "palette scale change must schedule persistence like the shortcut"
    );
}

#[test]
fn open_palette_reset_text_size_row_restores_focused_pane_font() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane).run_frames(2);
    let font = |h: &crate::testing::HostHarness| {
        let crate::host::pane::Pane::View(app) = &h.app.windows[0].panes[&pane] else {
            panic!("expected view pane")
        };
        let crate::host::pane::ViewRuntime::Builtin(b) = &app.runtime else {
            panic!("expected builtin")
        };
        b.font_size().unwrap()
    };
    let initial = font(&h);
    h.press_key(egui::Key::Equals, egui::Modifiers::COMMAND);
    h.press_key(egui::Key::Equals, egui::Modifiers::COMMAND);
    assert_eq!(font(&h), initial + 2.0);
    run_open_palette(&mut h, "reset text size");
    assert_eq!(font(&h), initial);
    assert!(!h.app.command_palette_open());
}

#[test]
fn palette_ui_scale_up_clamps_at_maximum_and_schedules_persist() {
    use crate::host::keys::Action;
    let mut h = crate::testing::HostHarness::new();
    for _ in 0..20 {
        palette_action(&mut h, Action::UiScaleUp);
    }
    assert_eq!(h.app.ui_scale, crate::app::ui_scale::UI_SCALE_MAX);
    assert!(h.app.ui_scale_persist_at.is_some());
    palette_action(&mut h, Action::UiScaleUp);
    assert_eq!(h.app.ui_scale, 2.0);
}

#[test]
fn palette_split_on_terminal_pane_adds_a_terminal() {
    use crate::host::keys::Action;
    for action in [Action::SplitRight, Action::SplitDown] {
        let mut h = crate::testing::HostHarness::new();
        h.add_focused_terminal();
        let before = h.pane_count();
        palette_action(&mut h, action.clone());
        assert_eq!(h.pane_count(), before + 1, "{action:?}");
    }
}

#[test]
fn palette_split_on_view_pane_mirrors_the_view_not_a_terminal() {
    use crate::host::keys::Action;
    for action in [Action::SplitRight, Action::SplitDown] {
        let mut h = crate::testing::HostHarness::new();
        let pane = h.add_test_pane();
        h.focus_pane(pane).run_frames(2);
        palette_action(&mut h, action.clone());
        let terminals = h.app.windows[0]
            .panes
            .values()
            .filter(|p| matches!(p, crate::host::pane::Pane::Terminal(_)))
            .count();
        assert_eq!(
                terminals, 0,
                "{action:?} on a view pane must mirror the view (shortcut behavior), never open a terminal"
            );
    }
}

#[test]
fn palette_review_notifications_toggles_like_the_shortcut() {
    use crate::host::keys::Action;
    let mut h = crate::testing::HostHarness::new();
    assert!(!h.app.attention_queue.open);
    palette_action(&mut h, Action::ToggleAttentionQueue);
    assert!(h.app.attention_queue.open);
    palette_action(&mut h, Action::ToggleAttentionQueue);
    assert!(!h.app.attention_queue.open);
    h.press_key(egui::Key::I, egui::Modifiers::COMMAND);
    assert!(h.app.attention_queue.open);
    palette_action(&mut h, Action::ToggleAttentionQueue);
    assert!(!h.app.attention_queue.open);
}

/// "Close selected panes" requires two panes and closes that selection.
#[test]
fn palette_close_selected_panes_is_listed_with_a_selection_and_closes_it() {
    let mut h = crate::testing::HostHarness::new();
    let a = h.add_test_pane();
    let b = h.add_test_pane();
    let c = h.add_test_pane();
    let context = h.app.router.active().context_id;
    h.app
        .set_context_columns(context, vec![vec![a], vec![b], vec![c]]);
    h.focus_pane(a).run_frames(2);
    let listed = |h: &mut crate::testing::HostHarness| {
        h.app
            .registered_command_unavailable(&PaletteCommand::CloseSelectedPanes)
            .is_none()
    };
    assert!(!listed(&mut h), "unavailable without a selection");
    h.app
        .run_palette_command(PaletteCommand::CloseSelectedPanes);
    h.run_frames(2);
    assert_eq!(
        h.app.windows[h.app.active_window].panes.len(),
        3,
        "with no selection the row closes nothing, not the focused pane"
    );
    let window = h.app.windows[h.app.active_window].window_id;
    h.app.host.extend_pane_selection(window, a, a);
    assert!(!listed(&mut h), "a selection of one is unavailable");
    h.app.host.clear_pane_selection(window);
    h.app.host.extend_pane_selection(window, a, b);
    h.focus_pane(b);
    assert!(listed(&mut h), "listed with a selection");
    h.app
        .run_palette_command(PaletteCommand::CloseSelectedPanes);
    h.run_frames(2);
    let open = &h.app.windows[h.app.active_window].panes;
    assert!(!open.contains_key(&a) && !open.contains_key(&b));
    assert!(open.contains_key(&c));
}

#[test]
fn palette_close_pane_runs_the_shortcut_ladder_first_step() {
    use crate::host::keys::Action;
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane).run_frames(2);
    let before = h.pane_count();
    h.app.attention_queue.open = true;
    h.app.sync_attention_queue_layer();
    palette_action(&mut h, Action::ClosePane);
    assert!(
        !h.app.attention_queue.open,
        "first ladder step closes the open attention queue"
    );
    assert_eq!(h.pane_count(), before, "the pane survives the first step");
    h.app.show_shortcuts = true;
    palette_action(&mut h, Action::ClosePane);
    assert!(!h.app.show_shortcuts);
    assert_eq!(h.pane_count(), before);
}

#[test]
fn palette_go_to_parent_context_closes_open_surface_first() {
    use crate::host::keys::Action;
    let mut h = crate::testing::HostHarness::new();
    h.app.attention_queue.open = true;
    h.app.sync_attention_queue_layer();
    palette_action(&mut h, Action::ContextZoomOut);
    assert!(!h.app.attention_queue.open);
}

#[test]
fn palette_close_context_refuses_the_only_context() {
    use crate::host::keys::Action;
    let mut h = crate::testing::HostHarness::new();
    let contexts = h.app.router.len();
    assert_eq!(contexts, 1);
    palette_action(&mut h, Action::CloseContext);
    assert_eq!(h.app.router.len(), contexts);
    assert!(h.app.pending_context_close.is_none());
}

#[test]
fn palette_jump_restores_the_last_parked_context() {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    let idx = h.app.router.active_idx();
    let window_id = h.app.windows[h.app.active_window].window_id;
    h.app.router.get_mut(idx).parked = true;

    let context_id = h.app.router.active().context_id;
    h.app.focus_palette_target(PaletteFocusTarget {
        context_id,
        window_id,
        pane_id: None,
    });

    assert!(!h.app.router.get(idx).parked);
    assert_eq!(h.app.router.active_idx(), idx);
    assert_eq!(h.app.active_window, 0);
}

#[test]
fn palette_jump_restores_the_selected_context_when_all_are_parked() {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    let first_idx = h.app.router.active_idx();
    h.app.router.get_mut(first_idx).parked = true;
    h.app.windows.push(test_window(7, 70, 1, 0, &[10], 0));
    h.app.router.push(crate::host::context::Context {
        name: "second-parked".to_string().into(),
        root: std::env::temp_dir(),
        description: None,
        context_id: 7,
        parent_id: None,
        depth: 0,
        parked: true,
    });

    h.app.focus_palette_target(PaletteFocusTarget {
        context_id: 7,
        window_id: 70,
        pane_id: Some(10),
    });

    assert!(h.app.router.get(0).parked, "other parked work stays parked");
    assert!(!h.app.router.get(1).parked, "selected work is restored");
    assert_eq!(h.app.router.active().context_id, 7);
    assert_eq!(h.app.active_window, 1);
}

#[test]
fn stale_agent_jump_leaves_focus_unchanged() {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    let active_window = h.app.active_window;
    let active_context = h.app.router.active().context_id;

    h.app.focus_palette_target(PaletteFocusTarget {
        context_id: 999,
        window_id: 999,
        pane_id: Some(123),
    });

    assert_eq!(h.app.active_window, active_window);
    assert_eq!(h.app.router.active().context_id, active_context);
}
