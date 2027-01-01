use super::*;







// ── Regression: layout flows ──────────────────────────────────────────────

/// Holding Control exposes every pane's centered ID, including a window
/// with just one pane. The two-pane layout is the control case for the
/// same production render path.
#[cfg(target_os = "macos")]
#[test]
fn ctrl_pane_id_overlay_renders_for_single_and_split_layouts() {
    fn pane_rect(h: &PlexiUiHarness, pane_id: PaneId) -> egui::Rect {
        h.with_app(|app| {
            let window = &app.windows[app.active_window];
            let tile_id = window
                .tree
                .tiles
                .iter()
                .find_map(|(tile_id, tile)| {
                    matches!(tile, egui_tiles::Tile::Pane(id) if *id == pane_id)
                        .then_some(tile_id)
                })
                .expect("pane tile");
            window.tree.tiles.rect(*tile_id).expect("painted pane rect")
        })
    }

    fn center_glyph_changed(
        without_ctrl: &image::RgbaImage,
        with_ctrl: &image::RgbaImage,
        pane_rect: egui::Rect,
    ) -> bool {
        let center = pane_rect.center();
        let x_start = (center.x - 20.0).max(0.0) as u32;
        let x_end = (center.x + 20.0).min(with_ctrl.width() as f32) as u32;
        let y_start = (center.y - 20.0).max(0.0) as u32;
        let y_end = (center.y + 20.0).min(with_ctrl.height() as f32) as u32;

        (y_start..y_end).any(|y| {
            (x_start..x_end).any(|x| without_ctrl.get_pixel(x, y) != with_ctrl.get_pixel(x, y))
        })
    }

    let screenshot_dir =
        std::env::temp_dir().join(format!("plexi-0630-pane-id-overlay-{}", std::process::id()));
    std::fs::create_dir_all(&screenshot_dir).expect("create screenshot directory");
    println!("pane ID overlay screenshots: {}", screenshot_dir.display());

    let mut single = PlexiUiHarness::new_sized(900.0, 600.0);
    single.step();
    let single_pane = add_focused_pane(&mut single);
    single.step();
    let single_off = single.render().expect("single Ctrl-off render");
    single.harness().input_mut().modifiers = egui::Modifiers::CTRL;
    single.step();
    let single_on = single.render().expect("single Ctrl-on render");
    single_off
        .save(screenshot_dir.join("single-ctrl-off.png"))
        .expect("save single Ctrl-off screenshot");
    single_on
        .save(screenshot_dir.join("single-ctrl-on.png"))
        .expect("save single Ctrl-on screenshot");
    assert!(
        center_glyph_changed(&single_off, &single_on, pane_rect(&single, single_pane)),
        "Control must paint the pane ID in a single-pane layout"
    );

    let mut split = PlexiUiHarness::new_sized(900.0, 600.0);
    split.step();
    let first_pane = add_focused_pane(&mut split);
    let second_pane = add_focused_pane(&mut split);
    split.with_app_mut(|app| {
        let window = &mut app.windows[app.active_window];
        let first_tile = window
            .tree
            .tiles
            .iter()
            .find_map(|(tile_id, tile)| {
                matches!(tile, egui_tiles::Tile::Pane(id) if *id == first_pane)
                    .then_some(*tile_id)
            })
            .expect("first pane tile");
        let second_tile = window
            .tree
            .tiles
            .iter()
            .find_map(|(tile_id, tile)| {
                matches!(tile, egui_tiles::Tile::Pane(id) if *id == second_pane)
                    .then_some(*tile_id)
            })
            .expect("second pane tile");
        window.tree.root = Some(
            window
                .tree
                .tiles
                .insert_horizontal_tile(vec![first_tile, second_tile]),
        );
        window.focused_pane = Some(first_tile);
    });
    split.step();
    let split_off = split.render().expect("split Ctrl-off render");
    split.harness().input_mut().modifiers = egui::Modifiers::CTRL;
    split.step();
    let split_on = split.render().expect("split Ctrl-on render");
    split_off
        .save(screenshot_dir.join("split-ctrl-off.png"))
        .expect("save split Ctrl-off screenshot");
    split_on
        .save(screenshot_dir.join("split-ctrl-on.png"))
        .expect("save split Ctrl-on screenshot");

    for pane_id in [first_pane, second_pane] {
        assert!(
            center_glyph_changed(&split_off, &split_on, pane_rect(&split, pane_id)),
            "Control must paint pane {pane_id}'s ID in a split layout"
        );
    }
}




#[test]
fn screenshot_columns_cmd_enter_zoom_toggle_one_and_multi_pane() {
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    let p1 = add_focused_pane(&mut h);
    h.run_steps(2);

    let p2 = h.with_app_mut(|app| {
        app.split_focused(true)
            .expect("split right for column 1")
    });
    h.run_steps(2);
    h.focus_pane(p2).unwrap();

    let p3 = h.with_app_mut(|app| {
        app.split_focused(false)
            .expect("split stacked pane inside column 1")
    });
    h.run_steps(2);

    h.with_app_mut(|app| {
        let ctx = app.router.active().context_id;
        app.set_context_columns(ctx, vec![vec![p1], vec![p2, p3]]);
    });
    h.run_steps(4);

    let tiled_shot = evidence_png!("_tiled_columns");
    h.save_screenshot(&tiled_shot)
        .expect("render tiled columns");

    // 1. Zoom the one-pane column (p1) via Cmd+Enter.
    h.focus_pane(p1).unwrap();
    h.run_steps(2);
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Enter);
    h.run_steps(4);
    h.with_app(|app| {
        assert!(
            app.windows[app.active_window].zoomed_pane.is_some(),
            "one-pane column must be zoomed"
        );
    });
    let one_pane_shot = evidence_png!("_one_pane_column_zoomed");
    h.save_screenshot(&one_pane_shot)
        .expect("render zoomed one-pane column");

    // Unzoom p1 via Cmd+Enter.
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Enter);
    h.run_steps(4);
    h.with_app(|app| {
        assert!(
            app.windows[app.active_window].zoomed_pane.is_none(),
            "one-pane column must be unzoomed"
        );
    });

    // 2. Zoom stacked pane in multi-pane column (p3) via Cmd+Enter.
    h.focus_pane(p3).unwrap();
    h.run_steps(2);
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Enter);
    h.run_steps(4);
    h.with_app(|app| {
        assert!(
            app.windows[app.active_window].zoomed_pane.is_some(),
            "multi-pane column pane must be zoomed"
        );
    });
    let multi_pane_shot = evidence_png!("_multi_pane_column_zoomed");
    h.save_screenshot(&multi_pane_shot)
        .expect("render zoomed multi-pane column pane");

    // Unzoom p3 via Cmd+Enter.
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Enter);
    h.run_steps(4);
    h.with_app(|app| {
        assert!(
            app.windows[app.active_window].zoomed_pane.is_none(),
            "multi-pane column pane must be unzoomed"
        );
    });
    let restored_shot = evidence_png!("_tiled_restored");
    h.save_screenshot(&restored_shot)
        .expect("render restored tiled columns");

    println!("Screenshots: {tiled_shot}, {one_pane_shot}, {multi_pane_shot}, {restored_shot}");
    for p in [
        &tiled_shot,
        &one_pane_shot,
        &multi_pane_shot,
        &restored_shot,
    ] {
        let _ = std::fs::remove_file(p);
    }
}








