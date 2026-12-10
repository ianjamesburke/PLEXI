use super::*;

#[test]
fn screenshot_command_palette_metadata_lane() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let first_pane_id = add_focused_pane(&mut h);
    let browser_root = h.workspace.path().to_path_buf();
    h.with_app_mut(|app| {
        let second_pane_id = app.host.alloc_pane_id();
        let view_pane = ViewPane {
            incarnation: Default::default(),
            pip_status: None,
            id: second_pane_id,
            runtime: ViewRuntime::Builtin(Box::new(crate::file_browser::FileBrowserView::new(
                browser_root.clone(),
            ))),
            workspace_root: browser_root.clone(),
            permissions: PluginPermissions::builtin(),
            manifest_id: "hidden-test".to_string(),
            name: "Hidden Test App".to_string(),
            pane_group: None,
            linked_pane_id: None,
            overlay_replaced: None,
            agent: None,
            slots: std::collections::HashMap::new(),
            semantic_state: Default::default(),
        };
        let win = &mut app.windows[app.active_window];
        win.panes
            .insert(second_pane_id, Pane::View(Box::new(view_pane)))
            .unwrap();
        let second_tile = win.tree.tiles.insert_pane(second_pane_id);
        if let Some(first_tile) = win.tree.root {
            let root = win
                .tree
                .tiles
                .insert_horizontal_tile(vec![first_tile, second_tile]);
            win.tree.root = Some(root);
            win.focused_pane = Some(first_tile);
        }
        let ctx_idx = app.router.active_idx();
        app.router.get_mut(ctx_idx).name = "Command Palette Metadata".to_string().into();
        let ctx_id = app.router.get(ctx_idx).context_id;
        let extra_a = app.host.alloc_pane_id();
        let extra_b = app.host.alloc_pane_id();
        let mut extra_panes = std::collections::HashMap::new();
        extra_panes.insert(
            extra_a,
            Pane::Portal(Box::new(PortalPane {
                pane_id: extra_a,
                target_context_id: extra_a + 10_000,
                context_state: None,
            })),
        );
        extra_panes.insert(
            extra_b,
            Pane::Portal(Box::new(PortalPane {
                pane_id: extra_b,
                target_context_id: extra_b + 10_000,
                context_state: None,
            })),
        );
        let mut extra_tiles = egui_tiles::Tiles::default();
        let extra_tile_a = extra_tiles.insert_pane(extra_a);
        let extra_tile_b = extra_tiles.insert_pane(extra_b);
        let extra_root = extra_tiles.insert_horizontal_tile(vec![extra_tile_a, extra_tile_b]);
        let extra_window_id = app.next_window_id;
        app.next_window_id += 1;
        app.windows.push(Window {
            name: "palette metadata extra".to_string(),
            path: crate::testing::scratch_context_root("ui"),
            tree: egui_tiles::Tree::new("palette metadata extra", extra_root, extra_tiles),
            panes: (extra_panes).into(),
            focused_pane: Some(extra_tile_a),
            zoomed_pane: None,
            grid_x: 1,
            grid_y: 0,
            window_id: extra_window_id,
            context_id: ctx_id,
            tree_history: Default::default(),
        });
        app.open_command_palette("");
    });
    h.run_steps(3);
    h.save_screenshot(&evidence_png!()).expect("render failed");
    assert!(
        h.with_app(|app| app.command_palette_open()
            && app.windows[app.active_window]
                .panes
                .contains_key(&first_pane_id)),
        "command palette should remain open over the populated context"
    );
    println!("Screenshot saved to {}", evidence_png!());
}

/// Stint 1458 critic blocker 4: a pointer press on the palette row
/// "Close selected panes" must not reach the pane under the palette (which
/// would clear the selection as a pane click), and closes exactly the
/// selected panes.
#[test]
fn palette_close_selected_row_by_pointer_closes_the_selection() {
    let (mut h, [a, b, c]) = three_column_fixture();
    h.focus_pane(a).unwrap();
    h.run_steps(1);
    h.with_app_mut(|app| app.extend_pane_selection(crate::host::keys::Direction::Right));
    h.run_steps(1);
    let window = h.with_app(|app| app.windows[app.active_window].window_id);
    h.with_app_mut(|app| {
        app.open_command_palette("close selected");
    });
    h.run_steps(3);
    let row = h.harness().get_by_label("Close selected panes").rect();
    let under = h.with_app(|app| {
        [a, b, c]
            .into_iter()
            .find(|p| app.visible_pane_rect(*p).is_some_and(|r| r.contains(row.center())))
    });
    assert!(under.is_some(), "the row sits over a pane, so a leaked press would hit it");
    let pos = row.center();
    h.harness().input_mut().events.push(egui::Event::PointerMoved(pos));
    h.step();
    h.harness().input_mut().events.push(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    h.step();
    assert_eq!(
        h.with_app(|app| app.host.pane_selection(window).map(|s| s.panes.clone())),
        Some(vec![a, b]),
        "the press on the palette row did not reach the pane under it"
    );
    h.harness().input_mut().events.push(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(3);
    let open: Vec<u64> =
        h.with_app(|app| app.windows[app.active_window].panes.keys().copied().collect());
    assert_eq!(open, vec![c], "exactly the selected panes closed");
}

/// Stint 1439: a pointer click on the palette row "Wrap selection or
/// enter pane" wraps the selection; the press does not reach the pane
/// under the palette and clear it first. Keyboard activation of the same
/// row is pinned by `wrap_tests`.
#[test]
fn palette_wrap_row_by_pointer_wraps_the_selection() {
    let (mut h, [a, b, _c]) = three_column_fixture();
    h.focus_pane(a).unwrap();
    h.run_steps(1);
    h.with_app_mut(|app| app.extend_pane_selection(crate::host::keys::Direction::Right));
    h.run_steps(1);
    let parent = h.with_app(|app| app.router.active().context_id);
    h.with_app_mut(|app| {
        app.open_command_palette("wrap selection");
    });
    h.run_steps(3);
    let row = h.harness().get_by_label("Wrap selection or enter pane").rect();
    assert!(
        h.with_app(|app| [a, b, _c]
            .into_iter()
            .any(|p| app.visible_pane_rect(p).is_some_and(|r| r.contains(row.center())))),
        "the row sits over a pane"
    );
    press_at(&mut h, row.center());
    h.run_steps(2);
    let child = h.with_app(|app| app.router.active().context_id);
    assert_ne!(child, parent, "the click wrapped the selection and entered the child");
    let wrapped: Vec<u64> = h.with_app(|app| {
        let mut v: Vec<u64> = app.windows[app.active_window].panes.keys().copied().collect();
        v.sort_unstable();
        v
    });
    assert_eq!(wrapped, vec![a, b]);
}

#[test]
fn config_chooser_offers_not_created_repo_row_for_plain_repo() {
    let mut h = PlexiUiHarness::new_sized(900.0, 700.0);
    let root = h.workspace_root().to_path_buf();
    assert!(
        !root.join(crate::config::workspace_channel_dir()).exists(),
        "plain repo has no channel dir"
    );
    h.with_app_mut(|app| {
        let index = app.router.active_idx();
        app.router.get_mut(index).root = root.clone();
        app.windows[app.active_window].path = root;
    });
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Comma);
    h.run_steps(3);
    assert!(h
        .harness()
        .query_by_label("Open config: this repo (not created yet)")
        .is_some());
}

#[test]
fn config_chooser_disables_repo_row_outside_workspace() {
    let mut h = PlexiUiHarness::new_sized(900.0, 700.0);
    let root = h.workspace_root().join("does-not-exist");
    h.with_app_mut(|app| {
        let index = app.router.active_idx();
        app.router.get_mut(index).root = root.clone();
        app.windows[app.active_window].path = root;
    });
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Comma);
    h.run_steps(3);
    assert!(h
        .harness()
        .query_by_label("Open config: everywhere")
        .is_some());
    assert!(h
        .harness()
        .query_by_label("Open config: this repo (not created yet)")
        .is_none());
    assert!(h
        .harness()
        .query_by_label("Open config: this repo")
        .is_some());
    h.with_app(|app| {
        let picker = app.host.picker(plexi_host_model::picker::PickerId::Palette).unwrap();
        let row = picker
            .rows()
            .iter()
            .find(|row| row.title == "Open config: this repo")
            .unwrap();
        assert_eq!(row.unavailable.as_deref(), Some("Open a workspace first"));
    });
}

/// Stint 1621 fixture: an ordinary pane plus an agent pane titled
/// "plexi-pm" in the active context, and an agent pane titled
/// "night-shift" alone in a second, inactive context. Returns
/// `(active_agent_pane, inactive_agent_pane, inactive_context_id)`.
fn seed_palette_agent_panes(h: &mut PlexiUiHarness) -> (u64, u64, u64) {
    add_focused_pane(h);
    let root = h.workspace.path().to_path_buf();
    h.with_app_mut(|app| {
        let agent_pane = |app: &mut crate::app::PlexiApp, name: &str| {
            let pane_id = app.host.alloc_pane_id();
            let pane = Pane::View(Box::new(ViewPane {
                incarnation: Default::default(),
                pip_status: None,
                id: pane_id,
                runtime: ViewRuntime::Builtin(Box::new(
                    crate::file_browser::FileBrowserView::new(root.clone()),
                )),
                workspace_root: root.clone(),
                permissions: PluginPermissions::builtin(),
                manifest_id: "terminal".to_string(),
                name: name.to_string(),
                pane_group: None,
                linked_pane_id: None,
                overlay_replaced: None,
                agent: Some(plexi_protocol::PaneAgentState {
                    pane_id,
                    state: plexi_protocol::AgentState::Working,
                    agent: "claude-code".to_string(),
                    detail: None,
                    session_id: None,
                }),
                slots: std::collections::HashMap::new(),
                semantic_state: Default::default(),
            }));
            (pane_id, pane)
        };

        let (active_id, active_pane) = agent_pane(app, "plexi-pm");
        let win = &mut app.windows[app.active_window];
        win.panes.insert(active_id, active_pane).unwrap();
        let agent_tile = win.tree.tiles.insert_pane(active_id);
        let first_tile = win.tree.root.expect("fixture pane is the root");
        let root_tile = win
            .tree
            .tiles
            .insert_horizontal_tile(vec![first_tile, agent_tile]);
        win.tree.root = Some(root_tile);
        win.focused_pane = Some(first_tile);

        let ctx_id = app.next_window_id;
        app.next_window_id += 1;
        app.router.push(crate::host::context::Context {
            name: "night-ctx".to_string().into(),
            root: root.clone(),
            description: None,
            context_id: ctx_id,
            parent_id: None,
            depth: 0,
            parked: false,
        });
        let (inactive_id, inactive_pane) = agent_pane(app, "night-shift");
        let mut tiles = egui_tiles::Tiles::default();
        let tile = tiles.insert_pane(inactive_id);
        let window_id = app.next_window_id;
        app.next_window_id += 1;
        app.windows.push(Window {
            name: "night-ctx".to_string(),
            path: root.clone(),
            tree: egui_tiles::Tree::new("night-ctx", tile, tiles),
            panes: (std::collections::HashMap::from([(inactive_id, inactive_pane)])).into(),
            focused_pane: Some(tile),
            zoomed_pane: None,
            grid_x: 1,
            grid_y: 0,
            window_id,
            context_id: ctx_id,
            tree_history: Default::default(),
        });
        app.context_active_window.insert(ctx_id, window_id);
        (active_id, inactive_id, ctx_id)
    })
}

/// Every palette result's selection key for `query`, in display order,
/// read by walking the selection down the list.
fn palette_result_keys(h: &mut PlexiUiHarness, query: &str) -> Vec<String> {
    h.with_app_mut(|app| {
        app.open_command_palette(query);
    });
    h.run_steps(2);
    let mut keys: Vec<String> = Vec::new();
    while let Some(key) = h.with_app(|app| app.palette_selected_key()) {
        if keys.last() == Some(&key) {
            break;
        }
        assert!(keys.len() < 500, "palette walk did not terminate");
        keys.push(key);
        h.harness().key_press(egui::Key::ArrowDown);
        h.step();
    }
    keys
}

fn keys_for_pane(keys: &[String], pane_id: u64) -> Vec<&String> {
    keys.iter()
        .filter(|key| key.rsplit('/').next() == Some(pane_id.to_string().as_str()))
        .collect()
}

/// Agent panes are findable by name in the active and inactive contexts.
#[test]
fn palette_finds_agent_pane_by_name_with_default_config() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    let (active_id, inactive_id, inactive_ctx) = seed_palette_agent_panes(&mut h);

    let keys = palette_result_keys(&mut h, "");
    assert_eq!(
        keys_for_pane(&keys, active_id),
        vec![&format!(
            "commands:focus/{}/{}/{active_id}",
            h.with_app(|app| app.router.active().context_id),
            h.with_app(|app| app.windows[app.active_window].window_id)
        )],
        "active-context unpack lists the agent pane as a pane row: {keys:?}"
    );

    let keys = palette_result_keys(&mut h, "plexi-pm");
    assert_eq!(keys_for_pane(&keys, active_id).len(), 1, "{keys:?}");

    let keys = palette_result_keys(&mut h, "night-shift");
    let hits = keys_for_pane(&keys, inactive_id);
    assert_eq!(hits.len(), 1, "inactive agent pane found by name: {keys:?}");
    assert!(
        hits[0].starts_with(&format!("commands:focus/{inactive_ctx}/")),
        "as a pane row in its own context: {hits:?}"
    );
    for query in ["plexi-pm", "night-shift"] {
        palette_result_keys(&mut h, query);
        h.with_app_mut(|app| {
            let rows = app
                .host
                .picker(plexi_host_model::picker::PickerId::Palette)
                .map_or(0, |picker| picker.rows().len());
            for _ in 0..rows {
                app.apply_palette_command(plexi_host_model::picker::PickerCommand::Move(
                    plexi_host_model::picker::Step::Up,
                ));
            }
        });
        h.run_steps(3);
        h.save_screenshot(&evidence_png!(format!("_{query}")))
            .expect("render failed");
    }
}

/// Commands still finds pane destinations through its own source.
#[test]
fn commands_stop_never_lists_files_or_agents() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    let (active_id, inactive_id, _) = seed_palette_agent_panes(&mut h);

    for (query, pane_id) in [
        ("", active_id),
        ("plexi-pm", active_id),
        ("night-shift", inactive_id),
    ] {
        let keys = palette_result_keys(&mut h, query);
        assert!(
            keys.iter().all(|key| key.starts_with("commands:")),
            "query {query:?}: only Commands-source rows: {keys:?}"
        );
        let hits = keys_for_pane(&keys, pane_id);
        assert_eq!(hits.len(), 1, "query {query:?}: exactly one row: {keys:?}");
        assert!(
            hits[0].starts_with("commands:focus/"),
            "query {query:?}: the pane row: {hits:?}"
        );
    }
    h.with_app(|app| {
        let picker = app
            .host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .expect("palette picker");
        assert_eq!(picker.active_stop().id, "commands");
    });
}

/// Visual review surface for stint 0565: the palette rendering an agent
/// fleet spread across two contexts, including a stint-0568-style squad
/// whose three panes share one title. Empty query shows the whole fleet;
/// the typed query proves the squad stays separable by agent name.
#[test]
fn screenshot_command_palette_agent_fleet() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    add_focused_pane(&mut h);
    let browser_root = h.workspace.path().to_path_buf();

    h.with_app_mut(|app| {
        let ctx_idx = app.router.active_idx();
        app.router.get_mut(ctx_idx).name = "plexi".to_string().into();

        let agent_pane = |app: &mut crate::app::PlexiApp,
                          pane_name: &str,
                          agent: &str,
                          state: plexi_protocol::AgentState,
                          detail: Option<&str>| {
            let pane_id = app.host.alloc_pane_id();
            let pane = Pane::View(Box::new(ViewPane {
                incarnation: Default::default(),
                pip_status: None,
                id: pane_id,
                runtime: ViewRuntime::Builtin(Box::new(
                    crate::file_browser::FileBrowserView::new(browser_root.clone()),
                )),
                workspace_root: browser_root.clone(),
                permissions: PluginPermissions::builtin(),
                manifest_id: "terminal".to_string(),
                name: pane_name.to_string(),
                pane_group: None,
                linked_pane_id: None,
                overlay_replaced: None,
                agent: Some(plexi_protocol::PaneAgentState {
                    pane_id,
                    state,
                    agent: agent.to_string(),
                    detail: detail.map(str::to_string),
                    session_id: None,
                }),
                slots: std::collections::HashMap::new(),
                semantic_state: Default::default(),
            }));
            (pane_id, pane)
        };

        // One agent alongside the ordinary pane in the active context.
        let (solo_id, solo) = agent_pane(
            app,
            "codex",
            "reviewer",
            plexi_protocol::AgentState::Working,
            Some("Read"),
        );
        let win = &mut app.windows[app.active_window];
        win.panes.insert(solo_id, solo).unwrap();
        let solo_tile = win.tree.tiles.insert_pane(solo_id);
        if let Some(first_tile) = win.tree.root {
            let root = win
                .tree
                .tiles
                .insert_horizontal_tile(vec![first_tile, solo_tile]);
            win.tree.root = Some(root);
            win.focused_pane = Some(first_tile);
        }

        // A three-pane squad in its own subcontext, all panes titled
        // "claude" — the stint 0568 shape this palette has to navigate.
        let squad_ctx_id = app.next_window_id;
        app.next_window_id += 1;
        app.router.push(crate::host::context::Context {
            name: "squad-alpha".to_string().into(),
            root: browser_root.clone(),
            description: None,
            context_id: squad_ctx_id,
            parent_id: None,
            depth: 0,
            parked: true,
        });

        let mut squad: Vec<(u64, Pane)> = [
            (
                "claude-code",
                plexi_protocol::AgentState::Working,
                Some("Edit"),
            ),
            ("claude-code", plexi_protocol::AgentState::Idle, None),
            (
                "claude-code",
                plexi_protocol::AgentState::Blocked,
                Some("Bash(just pr-install)"),
            ),
        ]
        .into_iter()
        .map(|(agent, state, detail)| agent_pane(app, "claude", agent, state, detail))
        .collect();
        let ordinary_id = app.host.alloc_pane_id();
        squad.push((
            ordinary_id,
            Pane::View(Box::new(ViewPane {
                incarnation: Default::default(),
                pip_status: None,
                id: ordinary_id,
                runtime: ViewRuntime::Builtin(Box::new(
                    crate::file_browser::FileBrowserView::new(browser_root.clone()),
                )),
                workspace_root: browser_root.clone(),
                permissions: PluginPermissions::builtin(),
                manifest_id: "file-browser".to_string(),
                name: "parked build log".to_string(),
                pane_group: None,
                linked_pane_id: None,
                overlay_replaced: None,
                agent: None,
                slots: std::collections::HashMap::new(),
                semantic_state: Default::default(),
            })),
        ));

        let mut squad_panes = std::collections::HashMap::new();
        let mut squad_tiles = egui_tiles::Tiles::default();
        let mut squad_tile_ids = Vec::new();
        for (pane_id, pane) in squad {
            squad_panes.insert(pane_id, pane);
            squad_tile_ids.push(squad_tiles.insert_pane(pane_id));
        }
        let squad_focused = squad_tile_ids[0];
        let squad_root = squad_tiles.insert_horizontal_tile(squad_tile_ids);
        let squad_window_id = app.next_window_id;
        app.next_window_id += 1;
        app.windows.push(Window {
            name: "squad-alpha".to_string(),
            path: browser_root.clone(),
            tree: egui_tiles::Tree::new("squad-alpha", squad_root, squad_tiles),
            panes: (squad_panes).into(),
            focused_pane: Some(squad_focused),
            zoomed_pane: None,
            grid_x: 1,
            grid_y: 0,
            window_id: squad_window_id,
            context_id: squad_ctx_id,
            tree_history: Default::default(),
        });
        app.context_active_window
            .insert(squad_ctx_id, squad_window_id);

        // A stale parked context is still a discoverable palette record,
        // but intentionally has no row action because there is no live
        // window to restore without desynchronizing router focus.
        app.router.push(crate::host::context::Context {
            name: "archived-without-window".to_string().into(),
            root: browser_root.clone(),
            description: None,
            context_id: app.next_window_id,
            parent_id: None,
            depth: 0,
            parked: true,
        });
        app.next_window_id += 1;

        app.open_command_palette("");
    });

    h.run_steps(3);
    h.save_screenshot(&evidence_png!()).expect("render failed");

    h.with_app_mut(|app| {
        app.set_palette_query("squad-alpha");
    });
    h.run_steps(3);
    h.save_screenshot(&evidence_png!("_context"))
        .expect("render failed");

    h.with_app_mut(|app| {
        app.set_palette_query("build log");
    });
    h.run_steps(3);
    h.save_screenshot(&evidence_png!("_pane"))
        .expect("render failed");

    h.with_app_mut(|app| {
        app.set_palette_query(" blocked ");
    });
    h.run_steps(3);
    h.save_screenshot(&evidence_png!("_agent"))
        .expect("render failed");

    // PAL-05 visual evidence uses the same seeded, live-agent corpus at
    // both responsive extremes. The narrow pass catches clipped headings,
    // chips, and search rows that a wide modal can hide.
    h.harness().set_size(egui::vec2(520.0, 400.0));
    h.run_steps(3);
    h.save_screenshot(&evidence_png!("_agent_narrow"))
        .expect("render failed");

    assert!(
        h.with_app(|app| app.command_palette_open()),
        "the palette should be open over all four agent panes"
    );
    println!(
        "Screenshots saved to /tmp/plexi_command_palette_agent_fleet*.png (wide + narrow)"
    );
}

#[test]
fn screenshot_catppuccin_latte_command_palette() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    add_focused_pane(&mut h);
    h.with_app_mut(|app| {
        let cfg = crate::ui::theme::preset_colors("catppuccin-latte")
            .expect("catppuccin latte preset must exist");
        app.colors = crate::ui::theme::Colors::from_config(&cfg);
        app.theme = crate::ui::theme::terminal_theme(
            &cfg,
            crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
        );
        crate::ui::theme::setup_style(&app.ctx, &app.colors);
        app.open_command_palette("");
    });
    h.run_steps(3);
    let img = h.render().expect("render failed");
    img.save(evidence_png!()).expect("save screenshot");
    // Probe the blank right gutter inside the modal. The image center can
    // land on a command description as the registered plugin list changes.
    let surface = img.get_pixel(img.width() * 3 / 4, img.height() / 2).0;
    let center_luma =
        (u16::from(surface[0]) + u16::from(surface[1]) + u16::from(surface[2])) / 3;
    assert!(
        center_luma > 180,
        "Catppuccin Latte palette surface should be light, got rgba={surface:?}"
    );
    println!("Screenshot saved to {}", evidence_png!());
}

#[test]
fn screenshot_command_palette_user_commands() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 1000.0);
    add_focused_pane(&mut h);
    h.with_app_mut(|app| {
        app.key_bindings
            .apply_user_keys(Some(&std::collections::HashMap::from([(
                "cmd+shift+y".into(),
                "run:build".into(),
            )])));
        app.palette_commands = vec![
            crate::cli::ResolvedUserCommand {
                name: "build".to_string(),
                run: Some("cargo build".to_string()),
                steps: Vec::new(),
                on_load: Vec::new(),
                description: Some("Build the project".to_string()),
                scope: crate::cli::UserCommandScope::Workspace,
                secrets: Vec::new(),
                split: false,
                args: Vec::new(),
            },
            crate::cli::ResolvedUserCommand {
                name: "test".to_string(),
                run: Some("cargo test".to_string()),
                steps: Vec::new(),
                on_load: Vec::new(),
                description: None,
                scope: crate::cli::UserCommandScope::Workspace,
                secrets: Vec::new(),
                split: false,
                args: Vec::new(),
            },
            crate::cli::ResolvedUserCommand {
                name: "deploy".to_string(),
                run: None,
                steps: Vec::new(),
                on_load: Vec::new(),
                description: None,
                scope: crate::cli::UserCommandScope::Global,
                secrets: Vec::new(),
                split: false,
                args: Vec::new(),
            },
        ];
        app.open_command_palette("build");
    });
    h.run_steps(3);
    h.with_app(|app| {
        let row = app
            .host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .unwrap()
            .rows()
            .iter()
            .find(|row| row.title == "build")
            .unwrap();
        let chord = crate::host::keys::parse_chord("cmd+shift+y").unwrap();
        let shortcut = crate::ui::shortcuts::egui_chord_label(chord);
        assert!(
            row.secondary.contains(&shortcut),
            "saved command should show its configured shortcut, got {:?}",
            row.secondary
        );
    });
    assert!(painted_texts(&mut h).iter().any(|(_, text)| text == "run"));
    h.save_screenshot(&evidence_png!()).expect("render failed");
    println!("Screenshot saved to {}", evidence_png!());
}

/// Stint 1393: Enter on a saved command with arguments shows its fields
/// under the kept query; the focused field takes the typing.
#[test]
fn screenshot_command_palette_argument_fields() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    add_focused_pane(&mut h);
    let command = |name: &str, description: &str, args: &[&str]| crate::cli::ResolvedUserCommand {
        name: name.to_string(),
        run: None,
        steps: vec!["true".to_string()],
        on_load: Vec::new(),
        description: Some(description.to_string()),
        scope: crate::cli::UserCommandScope::Workspace,
        secrets: Vec::new(),
        split: false,
        args: args.iter().map(|arg| arg.to_string()).collect(),
    };
    h.with_app_mut(|app| {
        app.palette_commands = vec![
            command(
                "worktree",
                "Create a worktree and open it in a new pane",
                &["branch"],
            ),
            command(
                "release-notes",
                "Draft notes between two tags",
                &["from tag", "to tag"],
            ),
        ];
        app.open_command_palette("worktree");
    });
    h.run_steps(3);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    h.harness()
        .event(egui::Event::Text("feature/1393-demo".into()));
    h.run_steps(3);
    h.with_app(|app| {
        let picker = app
            .host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .unwrap();
        let form = picker.form().expect("Enter moved into the fields");
        assert_eq!(
            form.fields()
                .iter()
                .map(|field| field.label.as_str())
                .collect::<Vec<_>>(),
            ["branch"]
        );
        assert_eq!(form.values(), ["feature/1393-demo"]);
        assert_eq!(picker.query(), "worktree");
    });
    let texts = painted_texts(&mut h);
    for label in ["branch", "worktree", "run", "back"] {
        assert!(
            texts.iter().any(|(_, text)| text == label),
            "{label:?} painted, got {texts:?}"
        );
    }
    h.save_screenshot(&evidence_png!()).expect("render failed");

    h.with_app_mut(|app| {
        app.close_command_palette();
        app.open_command_palette("release");
    });
    h.run_steps(3);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    h.harness().event(egui::Event::Text("v0.6.5".into()));
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    h.harness().event(egui::Event::Text("v0.6".into()));
    h.run_steps(3);
    h.with_app(|app| {
        let picker = app
            .host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .unwrap();
        let form = picker.form().expect("second field focused");
        assert_eq!(form.focused(), 1);
        assert_eq!(form.values(), ["v0.6.5", "v0.6"]);
    });
    h.save_screenshot(&evidence_png!("_two_fields"))
        .expect("render failed");
    println!(
        "Screenshots saved to {} and {}",
        evidence_png!(),
        evidence_png!("_two_fields")
    );
}

#[test]
fn command_palette_keeps_search_focus_after_scrolled_down_nav() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    add_focused_pane(&mut h);
    h.with_app_mut(|app| {
        app.palette_notes = (0..40)
            .map(|idx| crate::notes::NotePickerEntry {
                path: std::env::temp_dir().join(format!("palette-note-{idx}.md")),
                title: format!("Palette note {idx:02}"),
                preview: "Deterministic row for palette scrolling".to_string(),
                search_text: format!("palette note {idx:02} deterministic row"),
                tier_label: None,
                modified: None,
            })
            .collect();
        app.open_command_palette("");
    });

    h.run_steps(2);
    for _ in 0..18 {
        h.harness().key_press(egui::Key::ArrowDown);
        h.step();
    }
    h.run_steps(2);

    let (open, selected, focused) = h.with_app(|app| {
        (
            app.command_palette_open(),
            app.palette_selected_index().unwrap_or(0),
            app.ctx.memory(|m| m.focused()),
        )
    });
    assert!(
        open,
        "command palette should remain open during keyboard nav"
    );
    assert!(
        selected >= 18,
        "ArrowDown should advance selection into the scrolled list"
    );
    assert_eq!(
        focused,
        Some(egui::Id::new("palette_search")),
        "palette search must keep focus after scrolling down past the first page"
    );
}

// ── Stint 1391: the picker through the production input path ──

fn palette_picker(h: &PlexiUiHarness) -> (String, &'static str, Option<String>) {
    h.with_app(|app| {
        let picker = app
            .host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .expect("palette picker");
        (
            picker.query().to_owned(),
            picker.active_stop().id,
            app.palette_selected_key(),
        )
    })
}

fn type_palette_text(h: &mut PlexiUiHarness, text: &str) {
    for ch in text.chars() {
        let key = egui::Key::from_name(&ch.to_string()).expect("letter key");
        h.harness().key_press(key);
        h.harness()
            .input_mut()
            .events
            .push(egui::Event::Text(ch.to_string()));
        h.step();
    }
}

/// Stint 1391: Cmd+P then typing a, b, c reads "abc" in the field and in
/// the picker's one query; no key the picker claims writes into it.
#[test]
fn palette_typing_abc_reads_abc() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    add_focused_pane(&mut h);
    h.step();
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(2);
    assert!(h.with_app(|app| app.command_palette_open()));
    type_palette_text(&mut h, "abc");
    h.run_steps(2);
    assert_eq!(palette_picker(&h).0, "abc");
    assert!(
        h.harness().query_all_by_value("abc").next().is_some(),
        "the field shows the picker's query"
    );
    for (modifiers, key) in [
        (egui::Modifiers::NONE, egui::Key::ArrowDown),
        (egui::Modifiers::NONE, egui::Key::ArrowUp),
        (egui::Modifiers::NONE, egui::Key::Tab),
        (egui::Modifiers::SHIFT, egui::Key::Tab),
        (egui::Modifiers::COMMAND, egui::Key::J),
        (egui::Modifiers::COMMAND, egui::Key::K),
    ] {
        h.harness().key_press_modifiers(modifiers, key);
        h.step();
        assert_eq!(palette_picker(&h).0, "abc", "{modifiers:?}+{key:?}");
        assert_eq!(
            h.with_app(|app| app.ctx.memory(|m| m.focused())),
            Some(egui::Id::new("palette_search")),
            "{modifiers:?}+{key:?} keeps focus in the palette field"
        );
        assert!(
            h.harness().query_by_label("Empty directory").is_some(),
            "{modifiers:?}+{key:?} never reaches the explorer behind the palette"
        );
    }
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

const KEYBOARD_ROW: &str = "commands:cmd/toggle_shortcuts";

fn press(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

fn enter() -> egui::Event {
    press(egui::Key::Enter, egui::Modifiers::NONE)
}

fn down() -> egui::Event {
    press(egui::Key::ArrowDown, egui::Modifiers::NONE)
}

fn up() -> egui::Event {
    press(egui::Key::ArrowUp, egui::Modifiers::NONE)
}

fn pointer_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// One delivery: every event reaches the host in one egui pass, in order.
fn deliver(h: &mut PlexiUiHarness, events: Vec<egui::Event>) {
    h.harness().input_mut().events.extend(events);
    h.step();
}

fn palette_activations() -> Vec<String> {
    crate::overlays::command_palette::palette_test_log::take_activations()
}

fn palette_row_keys(h: &PlexiUiHarness) -> Vec<String> {
    h.with_app(|app| {
        app.host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .map(|picker| {
                picker
                    .rows()
                    .iter()
                    .map(|row| row.key.as_str().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    })
}

fn palette_row_title(h: &PlexiUiHarness, index: usize) -> String {
    h.with_app(|app| {
        app.host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .expect("palette picker")
            .rows()[index]
            .title
            .clone()
    })
}

/// Close whatever the last activation opened, then open the palette with
/// Cmd+P and let its first answer land. Returns the presented row keys.
fn reopen_palette(h: &mut PlexiUiHarness) -> Vec<String> {
    if h.with_app(|app| app.command_palette_open()) {
        h.harness().key_press(egui::Key::Escape);
        h.run_steps(2);
    }
    if h.with_app(|app| app.show_shortcuts) {
        h.harness().key_press(egui::Key::Escape);
        h.run_steps(2);
    }
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(3);
    assert!(h.with_app(|app| app.command_palette_open()));
    palette_activations();
    let keys = palette_row_keys(h);
    assert!(
        keys.len() >= 3,
        "the palette lists rows to choose: {keys:?}"
    );
    assert_ne!(keys[0], KEYBOARD_ROW);
    assert_ne!(keys[1], KEYBOARD_ROW);
    assert!(
        !keys[..2].iter().any(|key| key == "commands:cmd/quit"),
        "opening the palette must keep its existing initial rows: {keys:?}"
    );
    keys
}

fn palette_harness() -> PlexiUiHarness {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    add_focused_pane(&mut h);
    h.step();
    h
}

/// Stint 1391 review round 1: Enter acts at its position in the input
/// stream. Text before it is the query it accepts; text after it belongs
/// to the closed session and never reaches the pane behind the palette.
#[test]
fn palette_enter_acts_at_its_position_in_the_input_stream() {
    let mut h = palette_harness();
    let ime_commit = |text: &str| {
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit(text.to_owned())),
            egui::Event::Ime(egui::ImeEvent::Commit(text.to_owned())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ]
    };
    for (label, edit) in [
        ("text", vec![egui::Event::Text("keyboard".into())]),
        ("paste", vec![egui::Event::Paste("keyboard".into())]),
        ("ime", ime_commit("keyboard")),
    ] {
        reopen_palette(&mut h);
        let mut events = edit.clone();
        events.push(enter());
        deliver(&mut h, events);
        h.run_steps(3);
        assert_eq!(
            palette_activations(),
            vec![KEYBOARD_ROW.to_owned()],
            "{label} then Enter runs the edited query's best match"
        );

        let keys = reopen_palette(&mut h);
        let mut events = vec![enter()];
        events.extend(edit);
        deliver(&mut h, events);
        h.run_steps(3);
        assert_eq!(
            palette_activations(),
            vec![keys[0].clone()],
            "Enter then {label} runs the row selected before the edit"
        );
        assert!(
            h.harness().query_by_label("Empty directory").is_some(),
            "{label}: nothing reached the explorer behind the palette"
        );
    }
}

/// Stint 1391 review round 2: keys translate in arrival order, so Enter
/// before an arrow accepts the row it saw, and clamped arrows count one
/// by one.
#[test]
fn palette_keys_act_in_arrival_order() {
    let mut h = palette_harness();
    let cmd = egui::Modifiers::COMMAND;
    let cases: Vec<(&str, Vec<egui::Event>, usize)> = vec![
        ("Enter, Down", vec![enter(), down()], 0),
        ("Down, Enter", vec![down(), enter()], 1),
        (
            "Down, Down, Up, Enter",
            vec![down(), down(), up(), enter()],
            1,
        ),
        ("Up, Down, Enter", vec![up(), down(), enter()], 1),
        (
            "Cmd+J, Cmd+J, Cmd+K, Enter",
            vec![
                press(egui::Key::J, cmd),
                press(egui::Key::J, cmd),
                press(egui::Key::K, cmd),
                enter(),
            ],
            1,
        ),
    ];
    for (label, events, expected) in cases {
        let keys = reopen_palette(&mut h);
        deliver(&mut h, events);
        h.run_steps(3);
        assert_eq!(
            palette_activations(),
            vec![keys[expected].clone()],
            "{label}"
        );
    }
}

/// Stint 1391 review round 2: a pointer over rows painted for an older
/// query never chooses what a pending Enter runs, before or after the
/// Enter. A stale click alone runs nothing; a hover on current rows does.
#[test]
fn palette_stale_pointer_never_redirects_enter() {
    let mut h = palette_harness();
    let away = egui::pos2(4.0, 4.0);
    let row_center = |h: &mut PlexiUiHarness| {
        let title = palette_row_title(h, 1);
        h.harness().get_by_label(&title).rect().center()
    };

    reopen_palette(&mut h);
    let b = row_center(&mut h);
    deliver(&mut h, vec![egui::Event::PointerMoved(away)]);
    deliver(
        &mut h,
        vec![
            egui::Event::Paste("keyboard".into()),
            egui::Event::PointerMoved(b),
            enter(),
        ],
    );
    h.run_steps(3);
    assert_eq!(
        palette_activations(),
        vec![KEYBOARD_ROW.to_owned()],
        "move before Enter"
    );

    reopen_palette(&mut h);
    let b = row_center(&mut h);
    deliver(&mut h, vec![egui::Event::PointerMoved(away)]);
    deliver(
        &mut h,
        vec![
            egui::Event::Paste("keyboard".into()),
            enter(),
            egui::Event::PointerMoved(b),
        ],
    );
    h.run_steps(3);
    assert_eq!(
        palette_activations(),
        vec![KEYBOARD_ROW.to_owned()],
        "move after Enter"
    );

    reopen_palette(&mut h);
    let b = row_center(&mut h);
    deliver(&mut h, vec![egui::Event::PointerMoved(away)]);
    deliver(
        &mut h,
        vec![
            egui::Event::Paste("keyboard".into()),
            egui::Event::PointerMoved(b),
            pointer_button(b, true),
            pointer_button(b, false),
        ],
    );
    h.run_steps(3);
    assert!(
        palette_activations().is_empty(),
        "a stale click runs nothing"
    );

    let keys = reopen_palette(&mut h);
    let b = row_center(&mut h);
    deliver(&mut h, vec![egui::Event::PointerMoved(away)]);
    deliver(&mut h, vec![egui::Event::PointerMoved(b)]);
    deliver(&mut h, vec![enter()]);
    h.run_steps(3);
    assert_eq!(
        palette_activations(),
        vec![keys[1].clone()],
        "current hover, then Enter"
    );
}

/// Stint 1391: an Enter that waits for the edited query's rows freezes
/// the arrows before it and ignores the ones after; it runs once.
#[test]
fn palette_pending_enter_keeps_its_ordered_moves() {
    let mut h = palette_harness();
    reopen_palette(&mut h);
    deliver(&mut h, vec![egui::Event::Paste("pane".into())]);
    h.run_steps(2);
    let expected = palette_row_keys(&h);
    assert!(expected.len() >= 3, "query 'pane' lists rows: {expected:?}");

    reopen_palette(&mut h);
    deliver(
        &mut h,
        vec![egui::Event::Paste("pane".into()), down(), enter(), down()],
    );
    h.run_steps(4);
    assert_eq!(palette_activations(), vec![expected[1].clone()]);
}

/// Two file-browser panes side by side, the left one focused.
fn palette_over_two_panes() -> (PlexiUiHarness, PaneId, PaneId) {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    let left = add_focused_pane(&mut h);
    let right = add_focused_pane(&mut h);
    h.with_app_mut(|app| {
        let w = app.active_window;
        let tree = &mut app.windows[w].tree;
        let tiles = [left, right].map(|p| tree.tiles.find_pane(&p).expect("pane tile"));
        tree.root = Some(tree.tiles.insert_horizontal_tile(tiles.to_vec()));
        app.windows[w].focused_pane = Some(tiles[0]);
    });
    h.run_steps(3);
    (h, left, right)
}

fn focused_pane_id(h: &PlexiUiHarness) -> Option<PaneId> {
    h.with_app(|app| {
        let win = &app.windows[app.active_window];
        match win.tree.tiles.get(win.focused_pane?)? {
            egui_tiles::Tile::Pane(id) => Some(*id),
            egui_tiles::Tile::Container(_) => None,
        }
    })
}

fn pane_center(h: &PlexiUiHarness, pane: PaneId) -> egui::Pos2 {
    h.with_app(|app| {
        let tiles = &app.windows[app.active_window].tree.tiles;
        tiles
            .rect(tiles.find_pane(&pane).expect("pane tile"))
            .expect("pane laid out")
            .center()
    })
}

fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
    vec![
        egui::Event::PointerMoved(pos),
        pointer_button(pos, true),
        pointer_button(pos, false),
    ]
}

fn focus_left(h: &mut PlexiUiHarness, left: PaneId) {
    h.with_app_mut(|app| {
        let w = app.active_window;
        let tile = app.windows[w].tree.tiles.find_pane(&left);
        app.windows[w].focused_pane = tile;
    });
    h.run_steps(2);
    assert_eq!(focused_pane_id(h), Some(left));
}

/// Stint 1391, dismissal barrier (ledger row 152): a click in the same
/// delivery as the Escape that closes the palette, or in the delivery
/// whose logic completes a pending Enter, never reaches the pane the
/// palette covered. A fresh click afterwards focuses it as usual.
#[test]
fn palette_dismissal_never_clicks_through() {
    let (mut h, left, right) = palette_over_two_panes();
    let target = pane_center(&h, right);
    deliver(&mut h, click_events(target));
    h.run_steps(2);
    assert_eq!(
        focused_pane_id(&h),
        Some(right),
        "control: the click focuses"
    );

    focus_left(&mut h, left);
    reopen_palette(&mut h);
    h.save_screenshot(&evidence_png!()).expect("render failed");
    let mut events = vec![press(egui::Key::Escape, egui::Modifiers::NONE)];
    events.extend(click_events(target));
    deliver(&mut h, events);
    h.run_steps(2);
    assert!(!h.with_app(|app| app.command_palette_open()));
    assert_eq!(focused_pane_id(&h), Some(left), "Escape, click");

    // Opened and dismissed in one delivery: the palette never drew, so
    // no palette layer stands between the click and the pane.
    let mut events = vec![
        press(egui::Key::P, egui::Modifiers::COMMAND),
        press(egui::Key::Escape, egui::Modifiers::NONE),
    ];
    events.extend(click_events(target));
    deliver(&mut h, events);
    h.run_steps(2);
    assert!(!h.with_app(|app| app.command_palette_open()));
    assert_eq!(focused_pane_id(&h), Some(left), "Cmd+P, Escape, click");

    reopen_palette(&mut h);
    deliver(
        &mut h,
        vec![egui::Event::Paste("reset text size".into()), enter()],
    );
    assert!(h.with_app(|app| app.command_palette_open()), "Enter waits");
    deliver(&mut h, click_events(target));
    h.run_steps(2);
    assert_eq!(palette_activations().len(), 1);
    assert_eq!(focused_pane_id(&h), Some(left), "logic-time close, click");

    deliver(&mut h, click_events(target));
    h.run_steps(2);
    assert_eq!(focused_pane_id(&h), Some(right), "a fresh click focuses");
}

/// Stint 1391 review round 4: Cmd+P pressed and released in one delivery
/// closes the palette and leaves no host claim on P's release, so the
/// next P typed into a pane keeps its key-up.
#[test]
fn palette_closing_chord_retires_its_release_claim() {
    let mut h = palette_harness();
    reopen_palette(&mut h);
    let cmd = egui::Modifiers::COMMAND;
    deliver(
        &mut h,
        vec![
            press(egui::Key::P, cmd),
            egui::Event::Key {
                key: egui::Key::P,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: cmd,
            },
        ],
    );
    assert!(!h.with_app(|app| app.command_palette_open()));
    assert!(
        !h.with_app(|app| app.claimed_host_key_releases.contains(&egui::Key::P)),
        "P's release was delivered with the chord"
    );
}

/// Stint 1391 review round 4: Focus Approval lifts an actionable approval
/// above the open palette. An Enter in the same delivery is not the
/// palette's: no row runs and the request stays pending.
#[test]
fn palette_enter_after_focus_approval_runs_no_row() {
    let mut h = palette_harness();
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let id = monitor
        .file_needs_you(crate::broker::gate::NeedsYouFile {
            kind: crate::broker::gate::NeedsYouKind::Question,
            actor: crate::broker::principal::RecordOwner::Host("codex".into()),
            resource: "pane:1".into(),
            summary: "Continue?".into(),
            expires_at: None,
            run_tag: None,
        })
        .unwrap();
    reopen_palette(&mut h);
    let mut focus_approval = egui::Modifiers::COMMAND;
    focus_approval.alt = true;
    deliver(&mut h, vec![press(egui::Key::P, focus_approval), enter()]);
    h.run_steps(3);
    assert_eq!(
        h.with_app(|app| app.focus_stack.top().as_ref().copied()),
        Some(FocusKind::ApprovalBanner),
        "the approval took focus"
    );
    assert!(palette_activations().is_empty(), "no palette row ran");
    assert!(
        monitor
            .host_records()
            .question(&id)
            .is_some_and(|record| record.resolution.is_none()),
        "the request is still pending"
    );
}

/// Stint 1391: Cmd+P opens on the Commands stop with today's rows and
/// the first row selected; Tab and Shift+Tab keep the query. Enter runs the selected row.
// layout-surface: src/ui/picker.rs
// layout-states: Commands stop on an empty query (group headers, first row selected) and on a typed query; Files stop with a text preview, an image preview, the empty state, a narrow window, a cold index and a capped index; Dusk
// layout-minimum: Field over a scroll body of ListRows; rows elide through ListRow; the list keeps a minimum scroll height; the preview half drops below MODAL_WIDTH_MD
#[test]
fn palette_commands_stop() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    root_context_in_workspace(&mut h);
    add_focused_pane(&mut h);
    h.step();
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(3);
    let (query, stop, selected) = palette_picker(&h);
    assert_eq!((query.as_str(), stop), ("", "commands"));
    assert!(
        selected
            .as_deref()
            .is_some_and(|k| k.starts_with("commands:")),
        "a fresh palette selects its first row: {selected:?}"
    );
    h.harness().get_by_label("CONTEXTS");
    h.harness().get_by_label("COMMANDS");
    assert_layout_surface(&h, "scope_switcher");
    h.save_screenshot(&evidence_png!("_empty"))
        .expect("render failed");

    type_palette_text(&mut h, "keyboard");
    h.run_steps(2);
    let (_, _, selected) = palette_picker(&h);
    assert_eq!(
        selected.as_deref(),
        Some("commands:cmd/toggle_shortcuts"),
        "typed query selects its best match"
    );
    h.save_screenshot(&evidence_png!("_query"))
        .expect("render failed");
    for (modifiers, expected) in [
        (egui::Modifiers::NONE, "files"),
        (egui::Modifiers::SHIFT, "commands"),
    ] {
        h.harness().key_press_modifiers(modifiers, egui::Key::Tab);
        h.step();
        let (query, stop, _) = palette_picker(&h);
        assert_eq!((query.as_str(), stop), ("keyboard", expected));
    }
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    assert!(!h.with_app(|app| app.command_palette_open()));
    assert!(
        h.with_app(|app| app.show_shortcuts),
        "Enter ran the selected Keyboard shortcuts row"
    );
}

#[test]
fn palette_keyboard_shortcuts_row_paints_chord_symbol() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    h.with_app_mut(|app| app.open_command_palette("keyboard"));
    h.run_steps(3);
    h.harness().get_by_label("Keyboard shortcuts");
    let shortcut_detail = if cfg!(target_os = "macos") {
        "Show keyboard shortcuts reference · ⌘/"
    } else {
        "Show keyboard shortcuts reference · Ctrl+/"
    };
    painted_rect(&painted_texts(&mut h), shortcut_detail);
}

// ── Stint 1392: the Files stop ──

/// Root the active context in the harness's own workspace, so the Files
/// stop walks a tempdir rather than the system temp dir.
pub(super) fn root_context_in_workspace(h: &mut PlexiUiHarness) -> std::path::PathBuf {
    let root = h.workspace_root().to_path_buf();
    h.with_app_mut(|app| {
        let idx = app.router.active_idx();
        app.router.get_mut(idx).root = root.clone();
    });
    root
}

/// Step until `done` holds; the Files source and previews answer from
/// worker threads, so this waits on the wall clock.
fn wait_for_palette(h: &mut PlexiUiHarness, what: &str, done: impl Fn(&PlexiApp) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        h.step();
        if h.with_app(&done) {
            h.run_steps(2);
            return;
        }
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn palette_preview(app: &PlexiApp) -> Option<plexi_host_model::picker::PreviewStatus> {
    app.host
        .picker(plexi_host_model::picker::PickerId::Palette)
        .and_then(|picker| picker.preview().cloned())
}

fn open_files_stop(h: &mut PlexiUiHarness) {
    h.step();
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(2);
    h.harness().key_press(egui::Key::Tab);
    h.step();
    assert_eq!(palette_picker(h).1, "files");
}

fn seed_files_workspace(root: &std::path::Path) {
    std::fs::create_dir_all(root.join("docs")).expect("mkdir docs");
    std::fs::create_dir_all(root.join("assets")).expect("mkdir assets");
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("docs/notes.md"),
        "# Release notes\n\nPalette files preview body line.\n\n- Cmd+P, Tab, type, Enter\n- Text and images preview\n",
    )
    .expect("write notes");
    std::fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    println!(\"hi\");\n}\n",
    )
    .expect("write main");
    let photo = image::RgbaImage::from_fn(160, 96, |x, y| {
        image::Rgba([(x * 255 / 160) as u8, (y * 255 / 96) as u8, 180, 255])
    });
    photo
        .save(root.join("assets/photo.png"))
        .expect("write photo");
}

/// The three scope icons sit inside the search box, name their scope, and a
/// long query stops showing before the first icon at every size.
#[test]
fn palette_scope_icons_sit_in_the_search_box_clear_of_typed_text() {
    for (width, scale) in [(1168.0, 1.0), (360.0, 1.0), (1168.0, 1.5)] {
        let mut h = PlexiUiHarness::new_sized_scaled(width, 800.0, scale);
        add_focused_pane(&mut h);
        reopen_palette(&mut h);
        type_palette_text(&mut h, &"k".repeat(60));
        h.run_steps(2);
        let tabs: Vec<_> = ["Commands", "Files", "Agents"]
            .map(|name| {
                h.harness()
                    .get_by_role_and_label(egui::accesskit::Role::Tab, name)
                    .rect()
            })
            .into();
        let field = h
            .harness()
            .get_all_by_role(egui::accesskit::Role::TextInput)
            .map(|node| node.rect())
            .find(|rect| rect.contains_rect(tabs[0]))
            .expect("a search box holds the icons");
        for tab in &tabs {
            assert!(field.contains_rect(*tab), "{width}x{scale}: {tab:?} in {field:?}");
            assert!(tab.width() >= 20.0 && tab.height() >= 20.0, "{tab:?}");
        }
        assert!(tabs.windows(2).all(|pair| pair[0].right() <= pair[1].left()));
        let text_right = painted_text_clip_right(&mut h, "kkkk");
        assert!(
            text_right <= tabs[0].left(),
            "{width}x{scale}: typed text shows to {text_right}, icons start {}",
            tabs[0].left()
        );
    }
}

#[test]
fn palette_scope_switcher_preserves_focus_and_query() {
    let mut h = palette_harness();
    reopen_palette(&mut h);
    type_palette_text(&mut h, "keyboard");
    h.run_steps(2);
    assert_layout_surface(&h, "scope_switcher");
    h.harness().get_by_label("files");
    let trace = crate::testing::test_log::capture();
    h.harness().key_press(egui::Key::Tab);
    h.run_steps(2);
    assert_eq!(palette_picker(&h).1, "files");
    h.harness().get_by_label("agents");
    h.harness()
        .key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Tab);
    h.run_steps(2);
    assert_eq!(palette_picker(&h).1, "commands");
    h.harness()
        .get_by_role_and_label(egui::accesskit::Role::Tab, "Agents")
        .click();
    h.run_steps(2);
    let (query, stop, _) = palette_picker(&h);
    assert_eq!((query.as_str(), stop), ("keyboard", "agents"));
    h.with_app(|app| {
        assert_eq!(
            app.ctx.memory(|memory| memory.focused()),
            Some(egui::Id::new("palette_search")),
        );
    });
    let stops: Vec<_> = trace
        .records()
        .into_iter()
        .filter(|(_, line)| line.starts_with("picker: stop '"))
        .collect();
    assert_eq!(
        stops,
        ["files", "commands", "agents"].map(|stop| (
            log::Level::Info,
            format!("picker: stop '{stop}'"),
        )),
    );

    wait_for_palette(&mut h, "Agents results settled", |app| {
        app.palette_agents_load_count() >= 1
    });
    let commands = h
        .harness()
        .get_by_role_and_label(egui::accesskit::Role::Tab, "Commands")
        .rect()
        .center();
    press_at(&mut h, commands);
    assert_eq!(palette_picker(&h).1, "commands");
    wait_for_palette(&mut h, "Commands results restored", |app| {
        app.palette_selected_key().as_deref() == Some("commands:cmd/toggle_shortcuts")
    });
    // The Explorer behind the palette also shows an "Esc back" hint.
    let backs = h.harness().query_all_by_label("back").count();
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    h.run_steps(2);
    assert_eq!(
        h.harness().query_all_by_label("back").count(),
        backs + 1,
        "the actions list shows its back hint"
    );
    assert!(h.harness().query_by_label("Scope").is_none());
}

fn check_palette_scope_switcher_states(mut capture: impl FnMut(&mut PlexiUiHarness, &str, &str)) {
    use plexi_host_model::picker::PreviewStatus;
    use egui_kittest::kittest::by;

    for (name, width, height, scale) in [
        ("normal", 1168.0, 800.0, 1.0),
        ("narrow", 360.0, 680.0, 1.0),
        ("raised", 1168.0, 900.0, 1.5),
    ] {
        let mut h = PlexiUiHarness::new_sized_scaled(width, height, scale);
        let root = root_context_in_workspace(&mut h);
        seed_files_workspace(&root);
        seed_palette_waiting_agent(&mut h);
        h.step();
        h.harness()
            .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
        h.run_steps(3);
        for (stop, label) in [("commands", "Commands"), ("files", "Files"), ("agents", "Agents")] {
            assert_eq!(palette_picker(&h).1, stop);
            if stop == "files" {
                wait_for_palette(&mut h, "seeded Files results", |app| {
                    matches!(palette_preview(app), Some(PreviewStatus::Ready { .. }))
                });
            } else if stop == "agents" {
                wait_for_palette(&mut h, "seeded Agents results", |app| {
                    app.palette_agents_load_count() == 1
                });
                assert!(h
                    .harness()
                    .query_all_by_label("release-reviewer")
                    .next()
                    .is_some());
            }
            assert!(palette_picker(&h).2.is_some(), "{name} {stop} has results");
            h.harness().get(
                by().role(egui::accesskit::Role::Tab)
                    .label(label)
                    .predicate(|node| node.is_selected() == Some(true)),
            );
            assert_layout_surface(&h, "scope_switcher");
            capture(&mut h, name, stop);
            h.harness().key_press(egui::Key::Tab);
            h.run_steps(2);
        }
    }
}

#[test]
fn palette_scope_switcher_states() {
    check_palette_scope_switcher_states(|_, _, _| {});
}

// layout-surface: src/ui/scope_switcher.rs
#[test]
fn screenshot_palette_scope_switcher_states() {
    check_palette_scope_switcher_states(|h, size, stop| {
        h.save_screenshot(&evidence_png!(format!("_{size}_{stop}")))
            .expect("render failed");
    });
}

/// Stint 1392: Tab from Commands lists the active context's files with an
/// always-on preview: text, an image, the empty state, and no preview half
/// below the compact modal width.
// layout-surface: src/ui/picker.rs
#[test]
fn palette_files_stop_with_preview() {
    use plexi_host_model::picker::{PreviewBody, PreviewStatus};
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    let root = root_context_in_workspace(&mut h);
    seed_files_workspace(&root);
    open_files_stop(&mut h);

    type_palette_text(&mut h, "notes");
    wait_for_palette(&mut h, "text preview", |app| {
        matches!(
            palette_preview(app),
            Some(PreviewStatus::Ready(PreviewBody::Text { .. }))
        )
    });
    let selected = palette_picker(&h).2.expect("a selected file");
    assert!(selected.ends_with("docs/notes.md"), "{selected}");
    h.harness().get_by_label("notes.md");
    assert!(
        h.harness()
            .query_all_by_label_contains("Palette files preview body line")
            .next()
            .is_some(),
        "the text preview shows the file's body"
    );
    h.save_screenshot(&evidence_png!("_text"))
        .expect("render failed");

    h.with_app_mut(|app| app.set_palette_query("photo"));
    wait_for_palette(&mut h, "image preview", |app| {
        matches!(
            palette_preview(app),
            Some(PreviewStatus::Ready(PreviewBody::Image {
                width: 160,
                height: 96
            }))
        )
    });
    h.save_screenshot(&evidence_png!("_image"))
        .expect("render failed");

    h.with_app_mut(|app| app.set_palette_query("zzzqqq"));
    wait_for_palette(&mut h, "empty answer", |app| {
        app.host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .is_some_and(|picker| !picker.is_loading() && picker.rows().is_empty())
    });
    h.harness().get_by_label("No matching files");
    h.save_screenshot(&evidence_png!("_empty"))
        .expect("render failed");

    // Narrow: below the compact modal width the preview half is dropped.
    let mut narrow = PlexiUiHarness::new_sized(600.0, 800.0);
    let root = root_context_in_workspace(&mut narrow);
    seed_files_workspace(&root);
    open_files_stop(&mut narrow);
    type_palette_text(&mut narrow, "notes");
    wait_for_palette(&mut narrow, "narrow rows", |app| {
        matches!(
            palette_preview(app),
            Some(PreviewStatus::Ready(PreviewBody::Text { .. }))
        )
    });
    narrow.harness().get_by_label("notes.md");
    assert!(
        narrow
            .harness()
            .query_all_by_label_contains("Palette files preview body line")
            .next()
            .is_none(),
        "no preview half below the compact modal width"
    );
    narrow
        .save_screenshot(&evidence_png!("_narrow"))
        .expect("render failed");
}

#[test]
fn palette_files_read_shows_root_readme_first() {
    use plexi_host_model::picker::{PickerId, PreviewBody, PreviewStatus};

    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    let root = root_context_in_workspace(&mut h);
    for path in ["a/b", "worktrees/feature", ".git/info"] {
        std::fs::create_dir_all(root.join(path)).expect("fixture directory");
    }
    for (path, text) in [
        ("README.md", "# Workspace README\n\nStart here."),
        ("a/b/README.md", "# Nested README"),
        ("readfile.tcl", "# A Tcl script"),
        ("worktrees/feature/README.md", "# Excluded worktree"),
        (".git/info/exclude", "/worktrees/\n"),
    ] {
        std::fs::write(root.join(path), text).expect("fixture file");
    }
    open_files_stop(&mut h);
    type_palette_text(&mut h, "read");
    wait_for_palette(&mut h, "ranked Files rows and preview", |app| {
        app.host
            .picker(PickerId::Palette)
            .is_some_and(|picker| !picker.is_loading())
            && matches!(
                palette_preview(app),
                Some(PreviewStatus::Ready(PreviewBody::Text { .. }))
            )
    });
    h.with_app(|app| {
        let picker = app.host.picker(PickerId::Palette).expect("open palette");
        assert_eq!(picker.query(), "read");
        let first = picker.rows().first().expect("matching file");
        assert_eq!(first.title, "README.md");
        assert!(first.secondary.is_empty(), "first result is in the root");
        assert!(picker
            .rows()
            .iter()
            .all(|row| !row.secondary.starts_with("worktrees")));
    });
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

fn seed_palette_waiting_agent(h: &mut PlexiUiHarness) {
    add_focused_pane(h);
    h.with_app_mut(|app| {
        let id = app.host.alloc_pane_id();
        let mut term = TerminalPane::fixture(
            id,
            app.ctx.clone(),
            app.pty_event_tx.clone(),
            egui_term::BackendSettings {
                shell: "/bin/sh".into(),
                ..Default::default()
            },
            14.0,
        )
        .unwrap();
        term.agent_role = Some("release-reviewer".into());
        term.agent_harness = Some("codex".into());
        let win = &mut app.windows[app.active_window];
        win.panes
            .insert(id, Pane::Terminal(Box::new(term)))
            .unwrap();
        let agent_tile = win.tree.tiles.insert_pane(id);
        let root = win.tree.root.expect("fixture pane is laid out");
        win.tree.root = Some(
            win.tree
                .tiles
                .insert_horizontal_tile(vec![root, agent_tile]),
        );
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .unwrap();
        monitor
            .file_needs_you(crate::broker::gate::NeedsYouFile {
                kind: crate::broker::gate::NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::Host("palette-fixture".into()),
                resource: format!("pane:{id}"),
                summary: "Ship the release today?".into(),
                expires_at: None,
                run_tag: None,
            })
            .unwrap();
    });
}

/// Output the working agent printed, then an inline TUI's input box and
/// status lines, as a Claude Code pane draws them.
const WORKING_AGENT_SCRIPT: &str = "\
printf 'Reading src/host/pane.rs\\n'; \
printf 'The preview window was four rows deep, so it only held chrome.\\n'; \
printf 'I widened it to the newest twenty rows and kept the order.\\n'; \
printf 'Next: run the palette tests and check the screenshot.\\n'; \
printf '\\n'; \
printf '+------------------------------------------------+\\n'; \
printf '| > ask the agent anything                       |\\n'; \
printf '+------------------------------------------------+\\n'; \
printf '  opus | ctx 41%% | 2 background tasks\\n'; \
printf '  accept edits on (shift+tab to cycle)\\n'; \
sleep 300";

fn seed_working_agent(h: &mut PlexiUiHarness) -> u64 {
    add_focused_pane(h);
    seed_running_agent(h, "working-reviewer", WORKING_AGENT_SCRIPT)
}

/// A working Claude agent pane named `role` whose shell runs `script`.
fn seed_running_agent(h: &mut PlexiUiHarness, role: &str, script: &str) -> u64 {
    h.with_app_mut(|app| {
        let id = app.host.alloc_pane_id();
        let mut term = TerminalPane::fixture(
            id,
            app.ctx.clone(),
            app.pty_event_tx.clone(),
            egui_term::BackendSettings {
                shell: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                ..Default::default()
            },
            14.0,
        )
        .unwrap();
        term.agent_role = Some(role.into());
        term.agent_harness = Some("claude".into());
        term.agent = Some(plexi_protocol::PaneAgentState {
            pane_id: id,
            state: plexi_protocol::AgentState::Working,
            agent: "claude".into(),
            detail: None,
            session_id: None,
        });
        let win = &mut app.windows[app.active_window];
        win.panes
            .insert(id, Pane::Terminal(Box::new(term)))
            .unwrap();
        let agent_tile = win.tree.tiles.insert_pane(id);
        let root = win.tree.root.expect("fixture pane is laid out");
        win.tree.root = Some(
            win.tree
                .tiles
                .insert_horizontal_tile(vec![root, agent_tile]),
        );
        id
    })
}

/// Wait until pane `id` shows `marker`; markers stay short so a narrow pane
/// cannot wrap them.
fn wait_for_agent_output(h: &mut PlexiUiHarness, id: u64, marker: &str) {
    let deadline =
        std::time::Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    loop {
        h.run_steps(2);
        let ready = h.with_app_mut(|app| {
            app.windows[app.active_window]
                .panes
                .get(&id)
                .and_then(|pane| pane.as_terminal())
                .is_some_and(|term| {
                    term.backend
                        .capture_lines(30)
                        .iter()
                        .any(|line| line.contains(marker))
                })
        });
        if ready {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "working agent fixture did not print its output"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn palette_preview_shows_output_above_tui_chrome() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    let id = seed_working_agent(&mut h);
    wait_for_agent_output(&mut h, id, "background tasks");
    let preview = h
        .with_app_mut(|app| {
            app.windows[app.active_window]
                .panes
                .get(&id)
                .and_then(|pane| pane.as_terminal())
                .and_then(|term| term.capture_palette_preview())
        })
        .expect("a live pane with output has a preview");
    assert!(preview.contains("I widened it to the newest twenty rows"));
    assert!(preview.contains("accept edits on"));
}

#[test]
fn palette_preview_keeps_standby_saved_tail() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    let id = seed_working_agent(&mut h);
    let preview = h
        .with_app_mut(|app| {
            let term = app.windows[app.active_window]
                .panes
                .get_mut(&id)
                .and_then(|pane| pane.as_terminal_mut())
                .unwrap();
            term.standby_session = Some(
                serde_json::from_value(serde_json::json!({
                    "harness": "claude",
                    "session_id": "s1",
                    "last_state": plexi_protocol::AgentState::Working,
                    "tail_preview": "Saved standby tail",
                }))
                .expect("standby session"),
            );
            term.capture_palette_preview()
        })
        .expect("standby pane keeps its saved tail");
    assert_eq!(preview, "Saved standby tail");
}

#[test]
fn palette_agents_working_agent_preview_screenshot() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    let id = seed_working_agent(&mut h);
    wait_for_agent_output(&mut h, id, "background tasks");
    reopen_palette(&mut h);
    for _ in 0..2 {
        h.harness().key_press(egui::Key::Tab);
        h.run_steps(2);
    }
    assert_eq!(palette_picker(&h).1, "agents");
    wait_for_palette(&mut h, "Agents snapshot", |app| {
        app.palette_agents_load_count() == 1
    });
    h.harness().get_by_label("working-reviewer");
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// A lead agent that opened a PR earlier, then kept working: the PR number
/// is far above its tail, so only a scrollback match can find it.
const PR_LEAD_SCRIPT: &str = "\
printf 'Claiming stints 1955 and 1956\\n'; \
printf 'Pushed feature/stint-1956-1955-agents-preview-search\\n'; \
printf 'Opened PR #3485: Agents search matches what agents printed\\n'; \
printf 'https://github.com/example/plexi/pull/3485\\n'; \
for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25; do \
printf 'cargo test palette: step %s ok\\n' $i; done; \
printf 'CI on PR #3485 is green, waiting for review\\n'; \
for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25; do \
printf 'Reviewing follow-up item %s\\n' $i; done; \
printf '  opus | ctx 63%% | 1 background tasks\\n'; \
sleep 300";

#[test]
fn palette_agents_printed_match_preview() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    let working = seed_working_agent(&mut h);
    let lead = seed_running_agent(&mut h, "stint-lead", PR_LEAD_SCRIPT);
    wait_for_agent_output(&mut h, working, "accept edits");
    wait_for_agent_output(&mut h, lead, "item 25");
    reopen_palette(&mut h);
    for _ in 0..2 {
        h.harness().key_press(egui::Key::Tab);
        h.run_steps(2);
    }
    assert_eq!(palette_picker(&h).1, "agents");
    wait_for_palette(&mut h, "Agents snapshot", |app| {
        app.palette_agents_load_count() == 1
    });
    deliver(&mut h, vec![egui::Event::Paste("3485".into())]);
    h.run_steps(3);
    assert_eq!(palette_picker(&h).0, "3485");
    let rows: Vec<String> = h.with_app(|app| {
        app.host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .unwrap()
            .rows()
            .iter()
            .map(|row| row.key.as_str().to_owned())
            .collect()
    });
    assert_eq!(rows, [format!("agents:pane/{lead}")]);
    assert!(h
        .harness()
        .query_all_by_label_contains("Opened PR #3485")
        .next()
        .is_some());
    assert!(h
        .harness()
        .query_all_by_label_contains("CI on PR #3485 is green")
        .next()
        .is_some());
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

#[test]
fn palette_agents_stop_with_preview() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 800.0);
    seed_palette_waiting_agent(&mut h);
    reopen_palette(&mut h);
    for _ in 0..2 {
        h.harness().key_press(egui::Key::Tab);
        h.run_steps(2);
    }
    assert_eq!(palette_picker(&h).1, "agents");
    wait_for_palette(&mut h, "Agents snapshot", |app| {
        app.palette_agents_load_count() == 1
    });
    assert!(h
        .harness()
        .query_all_by_label("release-reviewer")
        .next()
        .is_some());
    h.harness()
        .get_by_label("Waiting for you: Ship the release today?");

    deliver(
        &mut h,
        vec![
            egui::Event::Paste("reviewer".into()),
            press(egui::Key::Enter, egui::Modifiers::COMMAND),
        ],
    );
    h.run_steps(2);
    h.harness().get_by_label("Close pane");
    h.harness()
        .get_by_label("Waiting for you: Ship the release today?");
    type_palette_text(&mut h, "close");
    h.run_steps(2);
    assert!(h.harness().query_by_label("Focus").is_none());
    h.harness().key_press(egui::Key::Escape);
    h.run_steps(2);
    assert_eq!(palette_picker(&h).0, "reviewer");
    h.harness()
        .get_by_label("Waiting for you: Ship the release today?");
    assert!(h
        .harness()
        .query_all_by_label("release-reviewer")
        .next()
        .is_some());
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// A view that records the events the host delivers to it.
struct PluginCommandRecorder(std::sync::Arc<std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>>);

impl crate::app::view_trait::View for PluginCommandRecorder {
    fn type_id(&self) -> &'static str {
        "plugin-command-recorder"
    }

    fn display_name(&self) -> String {
        "Palette Spell".to_string()
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn ui(&mut self, _ui: &mut egui::Ui, _ctx: &crate::app::view_trait::ViewRenderContext<'_>) {}

    fn queue_outbound_event(&mut self, event: plexi_protocol::PlexiEvent) {
        self.0.lock().expect("recorder events").push(event);
    }
}

const SPELL_PLUGIN: &str = "palette-spell";
const SPELL_ROW: &str = "commands:plugin/palette-spell.check";
const CLOSED_SPELL_COMMAND_MESSAGE: &str =
    "This command is unavailable because the plugin view was closed. Reopen the view and try again.";

/// Install a workspace plugin that contributes one manifest command.
pub(super) fn install_spell_plugin(root: &std::path::Path) {
    let plugin = crate::app::registry::workspace_plugins_dir(root).join(SPELL_PLUGIN);
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("manifest.toml"),
        r#"schema_version = 2
[plugin]
id = "palette-spell"
name = "Palette Spell"
version = "0.1.0"
[runtime]
kind = "python"
entry = "main.py"
[[contributes.views]]
id = "palette-spell.main"
default = true
[[contributes.commands]]
id = "palette-spell.check"
handler = "check_document"
"#,
    )
    .unwrap();
    std::fs::write(
        plugin.join("main.py"),
        r#"from plexi_sdk import events, state
from plexi_sdk.ui import Button, Column, Text


def init(size, args):
    return []


def update(event):
    if isinstance(event, events.UiAction):
        counter = {
            "palette-spell.check": "command",
            "check_document": "command",
            "count_button": "button",
            "private_handler": "private",
        }.get(event.handler_id)
        if counter:
            return [state.set(counter, state.get(counter, 0) + 1)]
    return []


def view():
    return Column([
        Text(f"Command runs: {state.get('command', 0)}"),
        Text(f"Button runs: {state.get('button', 0)}"),
        Text(f"Private runs: {state.get('private', 0)}"),
        Button("Count button", on_click="count_button"),
    ])
"#,
    )
    .unwrap();
    crate::host::plugin_admission::trust_workspace_plugins_for_test(root);
}

/// Open a recorder view of the spell plugin beside the root and focus it.
fn open_spell_view(
    h: &mut PlexiUiHarness,
    root: &std::path::Path,
) -> (
    PaneId,
    std::sync::Arc<std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>>,
) {
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let pane_id = open_spell_view_with(h, root, Box::new(PluginCommandRecorder(events.clone())));
    (pane_id, events)
}

/// Open `view` as a spell plugin view beside the root and focus it.
pub(super) fn open_spell_view_with(
    h: &mut PlexiUiHarness,
    root: &std::path::Path,
    view: Box<dyn crate::app::view_trait::View>,
) -> PaneId {
    let pane_id = h.with_app_mut(|app| {
        let pane_id = app.host.alloc_pane_id();
        let win = &mut app.windows[app.active_window];
        win.panes
            .insert(
                pane_id,
                Pane::View(Box::new(ViewPane {
                    incarnation: Default::default(),
                    pip_status: None,
                    id: pane_id,
                    runtime: ViewRuntime::Builtin(view),
                    workspace_root: root.to_path_buf(),
                    permissions: PluginPermissions::builtin(),
                    manifest_id: SPELL_PLUGIN.to_string(),
                    name: "Palette Spell".to_string(),
                    pane_group: None,
                    linked_pane_id: None,
                    overlay_replaced: None,
                    agent: None,
                    slots: std::collections::HashMap::new(),
                    semantic_state: Default::default(),
                })),
            )
            .unwrap();
        let tile = win.tree.tiles.insert_pane(pane_id);
        let root_tile = win.tree.root.expect("window has a root pane");
        win.tree.root = Some(win.tree.tiles.insert_horizontal_tile(vec![root_tile, tile]));
        win.focused_pane = Some(tile);
        pane_id
    });
    h.step();
    pane_id
}

fn spell_actions(
    events: &std::sync::Arc<std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>>,
) -> Vec<String> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            plexi_protocol::PlexiEvent::Action { action, .. } => Some(action.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn palette_lists_plugin_commands_only_while_their_view_is_open() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h).canonicalize().unwrap();
    install_spell_plugin(&root);
    add_focused_pane(&mut h);

    let keys = palette_result_keys(&mut h, "palette-spell");
    assert!(
        !keys.iter().any(|key| key == SPELL_ROW),
        "no view open, so no plugin command: {keys:?}"
    );
    h.with_app_mut(|app| app.close_command_palette());
    h.step();

    let (first, first_events) = open_spell_view(&mut h, &root);
    let (second, second_events) = open_spell_view(&mut h, &root);
    let keys = palette_result_keys(&mut h, "palette-spell");
    assert_eq!(
        keys.iter().filter(|key| *key == SPELL_ROW).count(),
        1,
        "one row per command, however many views: {keys:?}"
    );
    h.with_app_mut(|app| app.close_command_palette());
    h.step();

    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(2);
    type_palette_text(&mut h, "palette-spell.check");
    h.run_steps(2);
    assert_eq!(palette_picker(&h).2.as_deref(), Some(SPELL_ROW));
    h.with_app(|app| {
        let row = app
            .host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .unwrap()
            .rows()
            .iter()
            .find(|row| row.title == "palette-spell.check")
            .expect("plugin command row");
        assert_eq!(row.secondary, "Palette Spell", "row names its owner plugin");
    });
    h.save_screenshot(&evidence_png!()).expect("render failed");
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    assert_eq!(
        spell_actions(&second_events),
        ["check_document"],
        "the focused view {second} runs the handler"
    );
    assert!(
        spell_actions(&first_events).is_empty(),
        "the unfocused view {first} receives nothing"
    );
}

#[test]
fn palette_refuses_command_after_its_listed_view_closes() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h).canonicalize().unwrap();
    install_spell_plugin(&root);
    let third = add_focused_pane(&mut h);
    let (listed, _) = open_spell_view(&mut h, &root);
    let (survivor, events) = open_spell_view(&mut h, &root);
    h.focus_pane(third).unwrap();
    h.with_app_mut(|app| app.open_command_palette("palette-spell.check"));
    h.run_steps(2);
    assert_eq!(palette_picker(&h).2.as_deref(), Some(SPELL_ROW));

    let logs = crate::testing::test_log::capture();
    h.with_app_mut(|app| app.close_pane_by_id(listed));
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    assert!(
        spell_actions(&events).is_empty(),
        "the surviving view {survivor} must not run the closed view's command"
    );
    assert!(!h.with_app(|app| app.command_palette_open()));
    assert!(h.harness().query_by_label("Palette Spell").is_some());
    assert!(h
        .harness()
        .query_by_label(CLOSED_SPELL_COMMAND_MESSAGE)
        .is_some());
    assert!(logs
        .lines()
        .iter()
        .any(|line| line.contains("plugin::palette-spell:") && line.contains("view closed")));
}

fn closed_plugin_palette_command_toast() -> PlexiUiHarness {
    use crate::host::keys::Action;
    use plexi_host_model::picker::InputOrigin;

    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h).canonicalize().unwrap();
    install_spell_plugin(&root);
    add_focused_pane(&mut h);
    let (pane, _) = open_spell_view(&mut h, &root);
    h.with_app_mut(|app| {
        let context = app.windows[app.active_window].context_id;
        let target = app
            .context_view_commands(context, Some(pane))
            .into_iter()
            .find_map(|entry| match entry.action {
                Action::RunViewCommand(target) if target.command == "palette-spell.check" => {
                    Some(target)
                }
                _ => None,
            })
            .expect("the palette captured this command while the plugin was open");
        app.close_pane_by_id(pane);
        app.run_view_command(target, InputOrigin::Human, Vec::new());
    });
    h.run_steps(2);
    assert_eq!(
        h.harness().query_all_by_label("Copy plugin error").count(),
        1
    );
    h
}

#[test]
fn closed_plugin_palette_command_copies_its_logged_toast() {
    let logs = crate::testing::test_log::capture();
    let mut h = closed_plugin_palette_command_toast();
    h.harness().get_by_label("Copy plugin error").click();
    h.step();
    let copied = h
        .harness()
        .output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.as_str()),
            _ => None,
        })
        .expect("host emits the toast copy");
    assert!(copied.contains("palette-spell.check") && copied.contains("view closed"));
    assert_eq!(
        logs.lines()
            .iter()
            .filter(|line| line.as_str() == copied)
            .count(),
        1
    );
    h.step();
    assert!(painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "\u{eab2} Copied"));
    assert!(h.harness().query_by_label("Palette Spell").is_some());
    assert!(h
        .harness()
        .query_by_label(CLOSED_SPELL_COMMAND_MESSAGE)
        .is_some());
    let message = h
        .harness()
        .output()
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == CLOSED_SPELL_COMMAND_MESSAGE => {
                Some(&text.galley)
            }
            _ => None,
        })
        .expect("the toast paints its full explanation");
    assert_eq!(message.rows.len(), 2, "the toast needs two readable lines");
    assert!(!message.elided);
    let first_line = message.rows[0].text();
    let second_line = message.rows[1].text();
    assert_eq!(
        format!("{} {}", first_line.trim_end(), second_line.trim_start()),
        CLOSED_SPELL_COMMAND_MESSAGE,
        "the toast wraps between words"
    );
}

// layout-surface: src/app/view_commands.rs::draw_plugin_failure_toasts
// layout-states: Palette command refused after its plugin view closes
// layout-minimum: Show the plugin name above copy and dismiss controls in ToastShell
#[test]
fn screenshot_plugin_error_toast() {
    let mut h = closed_plugin_palette_command_toast();
    assert!(painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "\u{ebcc}"));
    h.save_screenshot(&evidence_png!())
        .expect("plugin error toast");
    h.harness().get_by_label("Copy plugin error").click();
    h.run_steps(2);
    assert!(painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "\u{eab2} Copied"));
    h.save_screenshot(&evidence_png!("_copied"))
        .expect("plugin error toast copied state");
}

const FAILURE_REASON: &str = "'pee poo' is not a valid branch name: it contains a space.";
const DANGER_MARK: &str = "\u{ea87}";
const DISMISS_X: &str = "\u{ea76}";

/// The failure toast a palette-launched saved command raises when its first
/// step fails: the `worktree` command run with a branch name git rejects.
/// Stint 1967: one compact row with a labelled Copy error and a countdown
/// ring that turns into an X on hover.
// layout-surface: src/ui/command_toast.rs
// layout-states: A palette-launched saved command running (spinner), finished (countdown ring), or failed at a step; ring drained part way; ring hovered
// layout-minimum: One row per run: mark, name and step or state, elided detail, then whole Copy error (failure only) and ring; actions drop below the text when the inline minimum does not fit
// layout-surface: src/ui/toast.rs
#[test]
fn screenshot_command_failure_toast() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h);
    let dir = root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("commands.toml"),
        "[commands.worktree]\nargs = [\"branch\"]\nsteps = [\"pane new --worktree $1 -n $1\", \"pane focus $1\"]\n",
    )
    .unwrap();
    add_focused_pane(&mut h);
    h.with_app_mut(|app| {
        app.queue_user_command_with_args("worktree", None, vec!["pee poo".into()]);
    });
    // The branch name is refused by the checkout worker, a pass later.
    let start = std::time::Instant::now();
    while !failure_toast_up(&h) {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "the run never failed"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.run_steps(1);
    }
    h.run_steps(2);
    // Spend part of the dwell so the ring shows a drained arc.
    h.with_app_mut(|app| app.command_toasts.age(std::time::Duration::from_secs(2)));
    h.run_steps(1);
    // Park the pointer on the toast's padding: hovering pauses the dwell, so
    // a slow frame cannot expire the toast before the captures.
    let toast = failure_toast_rect(&mut h);
    h.harness().hover_at(toast.min + egui::vec2(2.0, 2.0));
    h.run_steps(2);
    let texts = painted_texts(&mut h);
    let row = |label: &str| {
        texts
            .iter()
            .find(|(rect, text)| text == label && toast.contains_rect(*rect))
            .unwrap_or_else(|| panic!("{label:?} painted in the toast: {texts:#?}"))
            .0
    };
    let copy = row("Copy error");
    for label in [DANGER_MARK, "worktree \u{b7} step 1/2", FAILURE_REASON] {
        let rect = row(label);
        assert!(
            (rect.center().y - copy.center().y).abs() < 2.0,
            "{label:?} shares one row with Copy error: {rect:?} vs {copy:?}"
        );
    }
    assert!(
        !texts.iter().any(|(_, text)| text == DISMISS_X),
        "the ring shows until it is hovered"
    );
    assert_eq!(
        h.harness().query_all_by_label("Dismiss").count(),
        1,
        "the ring"
    );
    let reports = crate::ui::layout_report::snapshot(&h.harness().ctx);
    let violations: Vec<String> = reports
        .iter()
        .filter(|report| report.surface == "command_toast")
        .flat_map(|report| report.violations())
        .collect();
    assert!(
        reports
            .iter()
            .any(|report| report.surface == "command_toast"),
        "the toast reports its layout"
    );
    assert!(violations.is_empty(), "{violations:#?}");
    h.save_screenshot(&evidence_png!())
        .expect("command failure toast");
    // Hover the ring's corner so the cursor does not cover the X.
    let ring = h.harness().get_by_label("Dismiss").rect();
    h.harness()
        .hover_at(ring.right_bottom() - egui::vec2(2.0, 2.0));
    h.run_steps(2);
    assert!(
        painted_texts(&mut h)
            .iter()
            .any(|(_, text)| text == DISMISS_X),
        "hovering the ring swaps it for an X"
    );
    h.save_screenshot(&evidence_png!("_ring_hover"))
        .expect("command failure toast ring hover");
    h.harness().get_by_label("Dismiss").click();
    h.run_steps(2);
    assert_eq!(
        h.harness().query_all_by_label("Copy error").count(),
        0,
        "dismissed"
    );
}

fn failure_toast_rect(h: &mut PlexiUiHarness) -> egui::Rect {
    h.harness()
        .ctx
        .memory(|m| m.area_rect(egui::Id::new("command_toasts")))
        .expect("the failure toast is up")
}

/// A git repository at `root` whose `wtp` checkouts land inside it.
fn init_worktree_repo(root: &std::path::Path) {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "alpha"]);
    std::fs::write(
        root.join(".wtp.yml"),
        "version: \"1.0\"\ndefaults:\n  base_dir: worktrees\n",
    )
    .unwrap();
    std::fs::write(root.join(".gitignore"), "worktrees/\n.plexi*/\n").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "-m",
        "init",
    ]);
}

fn command_toast_violations(h: &mut PlexiUiHarness) -> Vec<String> {
    let reports = crate::ui::layout_report::snapshot(&h.harness().ctx);
    assert!(
        reports
            .iter()
            .any(|report| report.surface == "command_toast"),
        "the toast reports its layout"
    );
    reports
        .iter()
        .filter(|report| report.surface == "command_toast")
        .flat_map(|report| report.violations())
        .collect()
}

/// Stint 1960: the `worktree` command run from the palette shows a spinner
/// row naming the step while its checkout is prepared, then a finished row
/// with a countdown ring: the same compact bar as the failure toast.
// layout-surface: src/ui/command_toast.rs
#[test]
fn screenshot_command_progress_toast() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h);
    init_worktree_repo(&root);
    let dir = root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("commands.toml"),
        "[commands.worktree]\nargs = [\"branch\"]\nsteps = [\"pane new --worktree $1 -n $1\", \"pane focus $1\"]\n",
    )
    .unwrap();
    let invoker = add_focused_pane(&mut h);
    let release = crate::app::launch_checkout::probes::hold_next_preparation();
    h.with_app_mut(|app| {
        app.queue_user_command_with_args("worktree", None, vec!["fix-toast".into()]);
    });
    h.run_steps(3);
    let texts = painted_texts(&mut h);
    for label in [
        "worktree \u{b7} step 1/2",
        "pane new --worktree fix-toast -n fix-toast",
    ] {
        assert!(
            texts.iter().any(|(_, text)| text == label),
            "{label:?} painted: {texts:#?}"
        );
    }
    assert_eq!(h.harness().query_all_by_label("Running").count(), 1);
    assert_eq!(h.harness().query_all_by_label("Dismiss").count(), 0);
    let violations = command_toast_violations(&mut h);
    assert!(violations.is_empty(), "{violations:#?}");
    h.save_screenshot(&evidence_png!("_running"))
        .expect("command progress toast running");

    drop(release);
    let limit = crate::testing::load_aware_timeout(std::time::Duration::from_secs(60));
    let start = std::time::Instant::now();
    while h.with_app(|app| app.command_toasts.finished("worktree").is_none()) {
        assert!(start.elapsed() < limit, "the run never finished");
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.run_steps(1);
    }
    h.run_steps(2);
    let texts = painted_texts(&mut h);
    for label in ["worktree \u{b7} finished", "2 steps"] {
        assert!(
            texts.iter().any(|(_, text)| text == label),
            "{label:?} painted: {texts:#?}"
        );
    }
    assert_eq!(h.harness().query_all_by_label("Running").count(), 0);
    assert_eq!(h.harness().query_all_by_label("Dismiss").count(), 1);
    let violations = command_toast_violations(&mut h);
    assert!(violations.is_empty(), "{violations:#?}");
    h.save_screenshot(&evidence_png!("_finished"))
        .expect("command progress toast finished");
    h.with_app_mut(|app| {
        let pane = app.focused_pane_id().expect("the new pane");
        assert_ne!(pane, invoker, "the run ends on the new pane");
        app.close_pane_by_id(pane);
    });
}

/// Stint 1973: a palette command that prints ends on a finished row showing
/// its last output line, with Copy output on the same row; one that prints
/// nothing keeps the plain row with no copy action.
#[test]
fn screenshot_command_finished_toast_shows_output() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h);
    let dir = root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("commands.toml"),
        "[commands.deploy]\nsteps = [\"echo building; echo 'deployed to staging in 4.2s'\"]\n\
         [commands.quiet]\nsteps = [\"true\"]\n",
    )
    .unwrap();
    add_focused_pane(&mut h);
    fn run(h: &mut PlexiUiHarness, name: &str) -> egui::Rect {
        h.with_app_mut(|app| app.queue_user_command(name, None));
        let limit = crate::testing::load_aware_timeout(std::time::Duration::from_secs(30));
        let start = std::time::Instant::now();
        while h.with_app(|app| app.command_toasts.finished(name).is_none()) {
            assert!(start.elapsed() < limit, "{name} never finished");
            std::thread::sleep(std::time::Duration::from_millis(10));
            h.run_steps(1);
        }
        h.run_steps(2);
        // Hovering pauses the dwell, so a slow frame cannot expire the toast.
        let toast = failure_toast_rect(h);
        h.harness().hover_at(toast.min + egui::vec2(2.0, 2.0));
        h.run_steps(2);
        toast
    }
    let toast = run(&mut h, "quiet");
    let texts = painted_texts(&mut h);
    assert!(
        texts
            .iter()
            .any(|(rect, text)| text == "1 step" && toast.contains_rect(*rect)),
        "a run with no output keeps its summary: {texts:#?}"
    );
    assert_eq!(h.harness().query_all_by_label("Copy output").count(), 0);
    h.harness().get_by_label("Dismiss").click();
    h.run_steps(2);

    let toast = run(&mut h, "deploy");
    let texts = painted_texts(&mut h);
    let row = |label: &str| {
        texts
            .iter()
            .find(|(rect, text)| text == label && toast.contains_rect(*rect))
            .unwrap_or_else(|| panic!("{label:?} painted in the toast: {texts:#?}"))
            .0
    };
    let copy = row("Copy output");
    for label in ["deploy \u{b7} finished", "deployed to staging in 4.2s"] {
        let rect = row(label);
        assert!(
            (rect.center().y - copy.center().y).abs() < 2.0,
            "{label:?} shares one row with Copy output: {rect:?} vs {copy:?}"
        );
    }
    assert!(
        !texts.iter().any(|(_, text)| text.contains("building")),
        "only the last line shows: {texts:#?}"
    );
    let violations = command_toast_violations(&mut h);
    assert!(violations.is_empty(), "{violations:#?}");
    h.save_screenshot(&evidence_png!())
        .expect("command finished toast with output");
}

fn record_worktree_failure(h: &mut PlexiUiHarness) {
    h.with_app_mut(|app| {
        app.command_toasts
            .record_failure(crate::ui::command_toast::CommandFailure {
                run: 1,
                name: "worktree".into(),
                step: "1/2".into(),
                command: "pane new --worktree 'pee poo' -n 'pee poo'".into(),
                exit: 1,
                reason: FAILURE_REASON.into(),
            });
    });
    h.run_steps(2);
}

fn failure_toast_up(h: &PlexiUiHarness) -> bool {
    h.with_app(|app| app.command_toasts.get("worktree").is_some())
}

/// Stint 1967: the failure toast leaves on its own after its dwell of
/// unhovered time, holds while hovered, and leaves at once on a ring click.
#[test]
fn command_failure_toast_expires_holds_on_hover_and_dismisses_from_the_ring() {
    let capture = crate::testing::test_log::capture();
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    add_focused_pane(&mut h);
    let dwell = crate::ui::style::TOAST_DWELL_FAILURE;
    let past_dwell = dwell + std::time::Duration::from_millis(50);

    record_worktree_failure(&mut h);
    assert!(failure_toast_up(&h));
    h.with_app_mut(|app| app.command_toasts.age(past_dwell));
    h.run_steps(1);
    assert!(
        !failure_toast_up(&h),
        "gone after its dwell of unhovered time"
    );
    assert!(
        capture
            .records()
            .iter()
            .any(|(level, line)| *level == log::Level::Info
                && line == "user_command: failure toast expired name=\"worktree\" run=1 dwell=5s"),
        "{:#?}",
        capture.records()
    );

    record_worktree_failure(&mut h);
    h.harness().get_by_label("Copy error").hover();
    h.run_steps(2);
    h.with_app_mut(|app| app.command_toasts.age(past_dwell));
    h.run_steps(2);
    assert!(failure_toast_up(&h), "hovered time does not count down");

    h.harness().get_by_label("Dismiss").click();
    h.run_steps(2);
    assert!(!failure_toast_up(&h), "a ring click dismisses at once");
}

/// Stint 1967: the failure toast never takes keyboard focus, on arrival or
/// when its Copy error button is clicked.
#[test]
fn command_failure_toast_never_takes_focus() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let pane = add_focused_pane(&mut h);
    h.run_steps(2);
    let focus = |h: &mut PlexiUiHarness| {
        let egui_focus = h.harness().ctx.memory(|m| m.focused());
        h.with_app(|app| (app.focused_pane_id(), app.host_input_owner(), egui_focus))
    };
    let before = focus(&mut h);
    assert_eq!(before.0, Some(pane));
    record_worktree_failure(&mut h);
    assert!(failure_toast_up(&h));
    assert_eq!(focus(&mut h), before, "a toast appearing");
    h.harness().get_by_label("Copy error").click();
    h.run_steps(2);
    assert_eq!(focus(&mut h), before, "a click on Copy error");
}

fn open_python_spell_view(h: &mut PlexiUiHarness) -> PaneId {
    let pane = h.with_app_mut(|app| {
        app.launch_view_by_id_with_layout(SPELL_PLUGIN, Some("split_v".into()), &[], None)
            .expect("open registered Python plugin view");
        app.windows[app.active_window]
            .panes
            .values()
            .filter_map(Pane::as_view)
            .find(|view| {
                view.manifest_id == SPELL_PLUGIN && matches!(view.runtime, ViewRuntime::Python(_))
            })
            .expect("real Python plugin pane")
            .id
    });
    h.wait_for_view_frame(pane, Duration::from_secs(30))
        .expect("Python plugin rendered its first frame");
    h.run_steps(2);
    assert_spell_runs(h, pane, 0, 0);
    pane
}

fn assert_spell_runs(h: &mut PlexiUiHarness, pane: PaneId, command: usize, button: usize) {
    assert!(
        h.pane_has_label(pane, &format!("Command runs: {command}")),
        "expected {command} command runs"
    );
    assert!(
        h.pane_has_label(pane, &format!("Button runs: {button}")),
        "expected {button} button runs"
    );
    assert!(
        h.pane_has_label(pane, "Private runs: 0"),
        "private handler ran"
    );
}

fn wait_for_spell_label(h: &mut PlexiUiHarness, pane: PaneId, label: &str) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    loop {
        h.step();
        if h.pane_has_label(pane, label) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Python view never rendered {label:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn click_spell_button(h: &mut PlexiUiHarness, pane: PaneId, count: usize) {
    h.harness().get_by_label("Count button").click();
    wait_for_spell_label(h, pane, &format!("Button runs: {count}"));
}

#[test]
fn palette_runs_command_in_real_python_view() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h).canonicalize().unwrap();
    install_spell_plugin(&root);
    add_focused_pane(&mut h);
    let pane = open_python_spell_view(&mut h);

    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(2);
    type_palette_text(&mut h, "palette-spell.check");
    h.run_steps(2);
    assert_eq!(palette_picker(&h).2.as_deref(), Some(SPELL_ROW));
    assert!(painted_texts(&mut h).iter().any(|(_, text)| text == "run"));
    h.harness().key_press(egui::Key::Enter);

    wait_for_spell_label(&mut h, pane, "Command runs: 1");
    click_spell_button(&mut h, pane, 1);
    assert_spell_runs(&mut h, pane, 1, 1);
}

#[test]
fn palette_spell_refuses_before_reloaded_python_view_init() {
    use egui_kittest::kittest::NodeT;
    use plexi_host_model::picker::PickerCommand;

    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h).canonicalize().unwrap();
    install_spell_plugin(&root);
    add_focused_pane(&mut h);
    let pane = open_python_spell_view(&mut h);
    let logs = crate::testing::test_log::capture();

    h.with_app_mut(|app| {
        assert!(app.reload_view_pane(pane, "test"));
        // No paint or background tick between the reload and the Enter
        // action, so discovery targets the new guest before it receives Init.
        app.open_command_palette("palette-spell.check");
        app.refresh_command_palette();
        assert_eq!(app.palette_selected_key().as_deref(), Some(SPELL_ROW));
        app.apply_palette_command(PickerCommand::Accept(None, Default::default()));
    });
    let lines = logs.lines();
    assert!(
        !lines.iter().any(|line| {
            line.contains("command: dispatch id=plugin/palette-spell.check")
                || line.contains("command: plugin dispatch id=palette-spell.check")
        }),
        "pre-Init command was reported as dispatched: {lines:?}"
    );
    assert!(lines
        .iter()
        .any(|line| line.contains("palette-spell.check") && line.contains("initializing")));

    h.step();
    assert!(h.harness().query_by_label("Reloading...").is_some());
    assert!(h
        .harness()
        .get_by_label("Reload plugin")
        .accesskit_node()
        .is_disabled());
    assert!(painted_texts(&mut h).iter().any(|(_, text)| {
        text.contains("palette-spell.check") && text.contains("initializing")
    }));
    // The retained tree already says "Command runs: 0", but its buttons
    // cannot deliver input until the replacement's first frame commits.
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(15));
    while h.harness().query_by_label("Copy plugin error").is_some() {
        assert!(Instant::now() < deadline, "the replacement never admitted a view");
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    wait_for_spell_label(&mut h, pane, "Command runs: 0");
    click_spell_button(&mut h, pane, 1);
    assert_spell_runs(&mut h, pane, 0, 1);
}

#[test]
fn palette_spell_socket_actions_do_not_run_python_handlers() {
    use crate::app::ui_mailbox::{RecordingWake, UiMailbox};
    use crate::broker::caller::{PeerWitness, SocketCaller};
    use std::os::unix::fs::PermissionsExt;

    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h).canonicalize().unwrap();
    install_spell_plugin(&root);
    add_focused_pane(&mut h);
    // An authenticated pane caller needs a live PTY, but no user shell startup files.
    let shell = root.join("caller-shell");
    std::fs::write(&shell, "#!/bin/sh\nexec /usr/bin/env -i /bin/sh\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _shell = crate::host::shell::set_test_shell_override(shell.to_string_lossy());
    let terminal = h.with_app_mut(|app| {
        app.split_focused(true, None, false, false, Some(root))
            .expect("terminal for the pane caller")
    });
    h.run_steps(2);
    let shell = h.with_app(|app| {
        app.terminal_incarnation(terminal)
            .unwrap()
            .backend
            .child_pid()
    });
    let pane_peer = PeerWitness::for_live_pids(&[shell]);
    let outside_peer = PeerWitness::capture(std::process::id());
    h.with_app(|app| {
        assert!(matches!(
            app.classify_socket_peer(Some(&pane_peer)),
            SocketCaller::Pane(caller) if caller.terminal_pane == terminal
        ));
        assert!(matches!(
            app.classify_socket_peer(Some(&outside_peer)),
            SocketCaller::External(_)
        ));
    });
    let pane = open_python_spell_view(&mut h);
    let (mailbox, rx) =
        UiMailbox::channel(std::sync::Arc::new(RecordingWake::new()), "palette_spell");
    let mut observed = Vec::new();
    for (index, (caller, peer)) in [("pane", pane_peer), ("external", outside_peer)]
        .iter()
        .enumerate()
    {
        for action in ["private_handler", "palette-spell.check", "check_document"] {
            let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            let profile = crate::config::config_dir();
            let request = serde_json::to_string(&plexi_protocol::HostRequest::SendPaneAction {
                pane_id: pane,
                action: action.into(),
                args: Vec::new(),
                response_file: Some(crate::rpc::response_file_in(
                    &profile,
                    "palette-spell",
                    "json",
                )),
            })
            .unwrap();
            crate::app::handle_socket_line_in(
                &profile,
                &request,
                &mailbox,
                Some(peer),
                &mut server,
            );
            drop(server);
            h.with_app_mut(|app| app.service_pane_ipc_message(rx.try_recv().unwrap()));
            let reply = crate::testing::socket_policy_tests::read_client(client, action);
            assert_eq!(
                reply["ok"], true,
                "{caller} socket action {action}: {reply}"
            );
        }
        // The button event follows the socket events on the same guest input queue.
        click_spell_button(&mut h, pane, index + 1);
        observed.push((
            *caller,
            h.pane_has_label(pane, "Command runs: 0"),
            h.pane_has_label(pane, "Private runs: 0"),
        ));
    }
    assert_eq!(
        observed,
        [("pane", true, true), ("external", true, true)],
        "(caller, zero command runs, zero private runs)"
    );
}

#[test]
fn palette_spell_host_refuses_a_command_missing_from_the_manifest() {
    use crate::host::keys::Action;
    use plexi_host_model::picker::InputOrigin;

    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = root_context_in_workspace(&mut h).canonicalize().unwrap();
    install_spell_plugin(&root);
    add_focused_pane(&mut h);
    let pane = open_python_spell_view(&mut h);
    let logs = crate::testing::test_log::capture();

    h.with_app_mut(|app| {
        let context = app.windows[app.active_window].context_id;
        let mut target = app
            .context_view_commands(context, Some(pane))
            .into_iter()
            .find_map(|entry| match entry.action {
                Action::RunViewCommand(target) if target.command == "palette-spell.check" => {
                    Some(target)
                }
                _ => None,
            })
            .expect("discovered command");
        target.command = "palette-spell.missing".into();
        app.run_view_command(target, InputOrigin::Human, Vec::new());
    });
    assert!(logs.lines().iter().any(|line| {
        line.contains("palette-spell.missing") && line.contains("manifest does not declare")
    }));
    h.step();
    assert!(h.harness().query_by_label("Copy plugin error").is_some());
    click_spell_button(&mut h, pane, 1);
    assert_spell_runs(&mut h, pane, 0, 1);
}

/// Stint 1958: a `[keys]` chord on a saved command with arguments opens the
/// palette straight into its fields, with no query behind them.
#[test]
fn screenshot_chord_opens_saved_command_fields() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    add_focused_pane(&mut h);
    std::fs::write(
        crate::config::config_dir().join("commands.toml"),
        "[commands.worktree]\ndescription = \"Create a worktree and open it in a new pane\"\nargs = [\"branch\"]\nsteps = [\"true $1\"]\n",
    )
    .expect("write commands.toml");
    h.with_app_mut(|app| {
        app.key_bindings
            .apply_user_keys(Some(&std::collections::HashMap::from([(
                "cmd+shift+a".into(),
                "run:worktree".into(),
            )])));
        app.binding_table = crate::host::keys::build_binding_table(&app.key_bindings);
    });
    h.run_steps(2);
    h.harness().key_press_modifiers(
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        egui::Key::A,
    );
    h.run_steps(4);
    h.harness()
        .event(egui::Event::Text("feature/1958-demo".into()));
    h.run_steps(3);
    h.with_app(|app| {
        let picker = app
            .host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .expect("the chord opened the palette");
        let form = picker.form().expect("the chord opened the fields");
        assert_eq!(form.values(), ["feature/1958-demo"]);
        assert_eq!(picker.query(), "");
    });
    let texts = painted_texts(&mut h);
    for label in ["branch", "worktree"] {
        assert!(
            texts.iter().any(|(_, text)| text == label),
            "{label:?} painted, got {texts:?}"
        );
    }
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// Stint 2158: with the `assistant` experiment off, the palette's Open
/// Assistant row says so with the exact enable command the CLI prints, and
/// Enter on it opens no pane.
#[test]
fn screenshot_palette_open_assistant_with_experiment_off() {
    let _off = crate::release::set_test_experiments(&[]);
    let mut h = palette_harness();
    // The row names the running channel's CLI; pin one so the evidence reads as installed.
    let _channel = crate::config::set_test_channel("alpha");
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(2);
    type_palette_text(&mut h, "assistant");
    h.run_steps(2);
    let expected =
        crate::release::feature_unavailable_short_text(crate::release::ReleaseFeature::Assistant);
    assert_eq!(
        expected,
        "Experiment off: `plexi-alpha experiments enable assistant`, then restart"
    );
    let unavailable = h.with_app(|app| {
        app.host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .expect("palette picker")
            .rows()
            .iter()
            .find(|row| row.title == "Open Assistant")
            .expect("Open Assistant row")
            .unavailable
            .as_deref()
            .map(str::to_owned)
    });
    assert_eq!(unavailable.as_deref(), Some(expected.as_str()));
    h.save_screenshot(&evidence_png!()).expect("render failed");
    let panes = h.with_app(|app| app.windows.iter().map(|w| w.panes.len()).sum::<usize>());
    h.with_app_mut(|app| {
        let ctx = app.ctx.clone();
        app.dispatch_host_action(crate::host::keys::Action::OpenAssistant, &ctx);
    });
    h.run_steps(2);
    assert_eq!(
        h.with_app(|app| app
            .attention_queue
            .transient_hint
            .as_ref()
            .map(|(hint, _)| hint.to_string())),
        Some(expected),
        "activating the row says why"
    );
    assert_eq!(
        h.with_app(|app| app.windows.iter().map(|w| w.panes.len()).sum::<usize>()),
        panes,
        "an experiment-off row opens no pane"
    );
}

/// Stint 2159: the palette with `assistant` off and "open assistant" typed,
/// its Open Assistant row selected.
fn palette_on_unavailable_assistant_row() -> PlexiUiHarness {
    let mut h = palette_harness();
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(2);
    type_palette_text(&mut h, "open assistant");
    h.run_steps(2);
    assert_eq!(
        palette_selected_title(&h).as_deref(),
        Some("Open Assistant")
    );
    h
}

fn palette_selected_title(h: &PlexiUiHarness) -> Option<String> {
    h.with_app(|app| {
        app.host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .and_then(|picker| picker.selected_row())
            .map(|row| row.title.clone())
    })
}

fn palette_notice(h: &PlexiUiHarness) -> Option<String> {
    h.with_app(|app| {
        app.host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .filter(|picker| picker.is_open())
            .and_then(|picker| picker.notice().map(str::to_owned))
    })
}

/// Stint 2159: Enter on an unavailable row shows the row's reason in the
/// picker's footer in place of the key hints, and in the top-bar hint for
/// after the picker closes. It runs nothing and leaves the palette open;
/// editing the query brings the hints back.
#[test]
fn screenshot_enter_on_unavailable_palette_row_shows_its_reason() {
    let _off = crate::release::set_test_experiments(&[]);
    let _channel = crate::config::set_test_channel("alpha");
    let mut h = palette_on_unavailable_assistant_row();
    let expected =
        crate::release::feature_unavailable_short_text(crate::release::ReleaseFeature::Assistant);
    let panes = h.with_app(|app| app.windows.iter().map(|w| w.panes.len()).sum::<usize>());
    let shown = |h: &mut PlexiUiHarness| h.harness().query_all_by_label(&expected).count();
    let before = shown(&mut h);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    assert_eq!(
        palette_notice(&h),
        Some(expected.clone()),
        "the palette stays open with the notice"
    );
    assert!(shown(&mut h) > before, "the footer shows the reason");
    assert!(
        h.harness().query_by_label("navigate").is_none(),
        "the notice takes the key hints' place"
    );
    assert_eq!(
        h.with_app(|app| app
            .attention_queue
            .transient_hint
            .as_ref()
            .map(|(hint, _)| hint.clone())),
        Some(expected),
        "the top-bar hint says it too"
    );
    assert_eq!(
        h.with_app(|app| app.windows.iter().map(|w| w.panes.len()).sum::<usize>()),
        panes,
        "an unavailable row opens no pane"
    );
    h.save_screenshot(&evidence_png!()).expect("render failed");
    type_palette_text(&mut h, "x");
    h.run_steps(2);
    assert_eq!(palette_notice(&h), None);
    h.harness().get_by_label("navigate");
}

/// Stint 2159: a click on an unavailable row gives the same notice.
#[test]
fn click_on_unavailable_palette_row_shows_its_reason() {
    let _off = crate::release::set_test_experiments(&[]);
    let mut h = palette_on_unavailable_assistant_row();
    h.harness().get_by_label("Open Assistant").click();
    h.run_steps(2);
    assert_eq!(
        palette_notice(&h),
        Some(crate::release::feature_unavailable_short_text(
            crate::release::ReleaseFeature::Assistant
        ))
    );
}
