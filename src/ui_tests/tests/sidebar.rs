use super::*;

#[test]
fn parked_sidebar_dropdown_uses_shared_list_header() {
    let mut h = PlexiUiHarness::new_sized(900.0, 620.0);
    h.with_app_mut(|app| {
        app.sidebar_visible = true;
        app.parked_section_expanded = false;
        let mk = |id: u64, name: &str| crate::host::context::Context {
            name: name.to_string().into(),
            root: std::env::temp_dir().join(name),
            description: None,
            context_id: id,
            parked: true,
        };
        app.router.push(mk(70_001, "parked-alpha"));
        app.router.push(mk(70_002, "parked-beta"));
    });
    h.run_steps(2);
    h.with_app(|app| {
        assert_eq!(
            app.router.iter().filter(|ctx| ctx.parked).count(),
            2,
            "test setup should render a parked dropdown"
        );
        assert!(!app.parked_section_expanded);
    });
    h.save_screenshot(&evidence_png!()).expect("render failed");

    // Needs-you banners and context rows can move the header. Click its
    // rendered hit target so those layout changes cannot miss the control.
    let click = h
        .harness()
        .ctx
        .read_response(egui::Id::new("parked_divider"))
        .expect("parked dropdown header should be rendered")
        .rect
        .center();
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(click));
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::PointerButton {
            pos: click,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::PointerButton {
            pos: click,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
    h.run_steps(2);

    h.with_app(|app| {
        assert!(
            app.parked_section_expanded,
            "shared dropdown header should toggle the parked list"
        );
    });
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// While a context is being dragged, the Parked header renders even with
/// zero parked contexts so the drag has a drop target. Smoke test: set up
/// an in-progress drag and confirm the sidebar renders without panicking.
#[test]
fn dragging_context_shows_parked_drop_target() {
    let mut h = PlexiUiHarness::new_sized(900.0, 620.0);
    h.with_app_mut(|app| {
        app.sidebar_visible = true;
        app.parked_section_expanded = false;
        // Add a second active context so there is a drag source + a list.
        app.router.push(crate::host::context::Context {
            name: "second".to_string().into(),
            root: std::env::temp_dir().join("second"),
            description: None,
            context_id: 71_001,
            parked: false,
        });
        // Simulate an in-progress drag of the first context.
        app.drag_context = Some(0);
    });
    // Hover low in the sidebar where the (empty) Parked header renders.
    let pos = egui::pos2(28.0, 150.0);
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(pos));
    h.run_steps(2);
    h.with_app(|app| {
        assert_eq!(app.router.iter().filter(|c| c.parked).count(), 0);
        assert_eq!(app.drag_context, Some(0));
    });
    h.save_screenshot(&evidence_png!()).expect("render failed");
}




/// Stint 0749: the sidebar context list has no vertical scroll, so once
/// enough contexts stack up to exceed the panel's height the overflow
/// rows were unreachable — no scrollbar, no way to bring them into view.
/// Push enough contexts to overflow a short sidebar, then drive the
/// accessibility `ScrollIntoView` action (the same path a real scroll
/// gesture or keyboard nav ends up using) on the last row and confirm it
/// actually moves into the visible sidebar area.
#[test]
fn sidebar_scrolls_to_reach_contexts_past_the_panel_height() {
    let mut h = PlexiUiHarness::new_sized(900.0, 320.0);
    h.with_app_mut(|app| app.sidebar_visible = true);
    h.step();

    for n in 0..20 {
        push_sidebar_context(&mut h, &format!("ctx-{n}"), &format!("/tmp/ctx-{n}"));
    }
    h.run_steps(3);

    // The harness window is 320pt tall, so anything laid out well past
    // that is outside the visible sidebar area — proof this test is
    // actually exercising overflow, not a coincidentally-fitting list.
    let last_rect_before = h.harness().get_by_label("ctx-19").rect();
    assert!(
        last_rect_before.min.y > 320.0,
        "test setup: the last context should start out past the visible sidebar \
             area (rect={:?}), otherwise this test isn't exercising overflow",
        last_rect_before
    );

    h.harness().get_by_label("ctx-19").scroll_to_me();
    h.run_steps(3);

    let last_rect_after = h.harness().get_by_label("ctx-19").rect();
    assert!(
        last_rect_after.min.y < last_rect_before.min.y,
        "scrolling the sidebar must move an overflowed context row toward the \
             visible area (before={:?}, after={:?}) — a bare Panel with no ScrollArea \
             never moves row rects in response to a scroll action",
        last_rect_before,
        last_rect_after
    );
}

/// Stint 0715: visual review surface for the first-run sidebar — exactly
/// one context, so the close zone is suppressed and the row is at its
/// widest text budget. This is the state that used to ramp the panel to
/// its `size_range` maximum, clip the row card, and leave a dead strip
/// between the sidebar and the central pane.
#[test]
fn screenshot_single_context_sidebar() {
    let mut h = PlexiUiHarness::new_sized_ppp(1280.0, 800.0, 2.0);
    h.with_app_mut(|app| app.sidebar_visible = true);
    h.run_steps(6);
    h.with_app(|app| {
        assert_eq!(app.router.len(), 1, "first-run is a single context");
    });
    h.save_screenshot(&evidence_png!()).expect("render failed");
}


/// Stint 0726: visual proof that the sidebar shows the new project's
/// basename immediately after an explicit root change, not the stale
/// automatic name from before the move.
#[test]
fn screenshot_sidebar_auto_name_follows_root_change() {
    let mut h = PlexiUiHarness::new_sized_ppp(1280.0, 800.0, 2.0);
    let parent = tempfile::tempdir().expect("tempdir");
    let new_root = parent.path().join("plexi-target-project");
    std::fs::create_dir(&new_root).expect("target project dir");

    h.with_app_mut(|app| {
        app.sidebar_visible = true;
        let idx = app.router.active_idx();
        app.router.get_mut(idx).name = crate::host::context::ContextName::auto("stale-name");
        let context = app.router.active().context_id;
        app.commit_context_root(context, &new_root).unwrap();
        assert_eq!(
            app.router.get(idx).name.displayed(),
            "plexi-target-project",
            "sidebar label must resolve to the new root's basename"
        );
    });
    h.run_steps(6);
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// Push a second spatial window onto `context_id` and return its index, so
/// a sidebar row can be seeded with more than one pip capsule.
fn push_window_for_context(
    h: &mut PlexiUiHarness,
    context_id: u64,
    grid_x: u32,
    path: &str,
) -> usize {
    h.with_app_mut(|app| {
        let window_id = app.next_window_id;
        app.next_window_id += 1;
        app.windows.push(crate::host::context::Window {
            name: String::new(),
            path: std::path::PathBuf::from(path),
            tree: egui_tiles::Tree::empty("sidebar-row-states"),
            panes: Default::default(),
            focused_pane: None,
            zoomed_pane: None,
            grid_x,
            grid_y: 0,
            window_id,
            context_id,
        });
        app.windows.len() - 1
    })
}


/// Seed a context with a name, a root path, and its own window, returning
/// `(router index, context id, window index)`.
fn push_sidebar_context(h: &mut PlexiUiHarness, name: &str, root: &str) -> (usize, u64, usize) {
    let (idx, context_id) = h.with_app_mut(|app| {
        let context_id = app.next_window_id;
        app.next_window_id += 1;
        app.router.push(crate::host::context::Context {
            name: name.to_string().into(),
            root: std::path::PathBuf::from(root),
            description: None,
            context_id,
            parked: false,
        });
        (app.router.len() - 1, context_id)
    });
    let window_idx = push_window_for_context(h, context_id, 0, root);
    (idx, context_id, window_idx)
}





/// Stint 0713: at the minimum window width (400pt) and across standard
/// widths (520pt, 800pt, 1280pt), the sidebar must clamp so that at least
/// `style::SIDEBAR_CONTENT_MIN_W` (260pt) of usable content area remains.
#[test]
fn sidebar_preserves_content_area_floor_at_minimum_and_standard_window_widths() {
    for (window_w, expected_sidebar_w) in [
        (400.0, crate::ui::style::SIDEBAR_MIN_W),
        (520.0, crate::ui::style::SIDEBAR_DEFAULT_W),
        (800.0, crate::ui::style::SIDEBAR_DEFAULT_W),
        (1280.0, crate::ui::style::SIDEBAR_DEFAULT_W),
    ] {
        let mut h = PlexiUiHarness::new_sized(window_w, 320.0);
        h.step();
        add_focused_pane(&mut h);
        h.with_app_mut(|app| {
            app.sidebar_visible = true;
        });
        h.run_steps(2);
        if (window_w - 400.0).abs() < f32::EPSILON {
            let shot = evidence_png!("_400pt");
            h.save_screenshot(&shot)
                .expect("save 400pt sidebar clamp screenshot");
        }
        let sidebar_w = h.with_app(|app| {
            egui::containers::panel::PanelState::load(&app.ctx, egui::Id::new("sidebar"))
                .expect("sidebar panel state must exist")
                .rect
                .width()
        });
        assert!(
            (sidebar_w - expected_sidebar_w).abs() <= 1.0,
            "at window_w={window_w}, expected sidebar width {expected_sidebar_w}, got {sidebar_w}"
        );
        let content_w = window_w - sidebar_w;
        assert!(
            content_w + 0.5 >= crate::ui::style::SIDEBAR_CONTENT_MIN_W,
            "at window_w={window_w}, content width {content_w} must be >= SIDEBAR_CONTENT_MIN_W ({})",
            crate::ui::style::SIDEBAR_CONTENT_MIN_W
        );
    }
}

// ── s8 pixel-grid + typography evidence (stints 0527–0530) ──────────────





