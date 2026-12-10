use super::*;

fn sidebar_width(h: &HostHarness) -> f32 {
    egui::containers::panel::PanelState::load(&h.ctx, egui::Id::new("sidebar"))
        .expect("sidebar panel state must exist after a frame")
        .rect
        .width()
}

#[test]
fn single_context_sidebar_settles_at_default_width() {
    let mut h = HostHarness::new();
    h.app.sidebar_visible = true;
    assert_eq!(h.app.router.len(), 1, "setup: first-run is one context");

    h.run_frames(2);
    let settled = sidebar_width(&h);
    assert_eq!(
        settled,
        crate::ui::style::SIDEBAR_DEFAULT_W,
        "a single-context sidebar must settle at SIDEBAR_DEFAULT_W"
    );

    h.run_frames(20);
    assert_eq!(
        sidebar_width(&h),
        settled,
        "the sidebar must not grow frame over frame — a widening panel means \
             the context row is again allocating more than the panel's width"
    );
}

#[test]
fn sidebar_clamps_to_preserve_content_floor_and_restores_on_widen() {
    let mut h = HostHarness::new();
    h.app.sidebar_visible = true;

    let frame_at = |h: &mut HostHarness, width: f32| {
        h.frame(RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 600.0),
            )),
            ..Default::default()
        });
    };

    // Start at standard 1280pt: settles at SIDEBAR_DEFAULT_W (220pt).
    frame_at(&mut h, 1280.0);
    frame_at(&mut h, 1280.0);
    assert_eq!(sidebar_width(&h), crate::ui::style::SIDEBAR_DEFAULT_W);

    // Shrink to minimum window width 400pt: sidebar must clamp to 140pt so
    // content area retains at least SIDEBAR_CONTENT_MIN_W (260pt).
    frame_at(&mut h, 400.0);
    frame_at(&mut h, 400.0);
    let w_400 = sidebar_width(&h);
    assert_eq!(
        w_400,
        crate::ui::style::SIDEBAR_MIN_W,
        "at 400pt window width, sidebar must clamp to SIDEBAR_MIN_W (140pt)"
    );
    assert!(
        400.0 - w_400 >= crate::ui::style::SIDEBAR_CONTENT_MIN_W,
        "at 400pt window width, remaining content area ({}) must be >= SIDEBAR_CONTENT_MIN_W ({})",
        400.0 - w_400,
        crate::ui::style::SIDEBAR_CONTENT_MIN_W
    );

    // Widen back to 800pt and 1280pt: sidebar must restore to its desired
    // default width (220pt) instead of staying stuck at 140pt.
    for window_w in [520.0, 800.0, 1280.0] {
        frame_at(&mut h, window_w);
        frame_at(&mut h, window_w);
        let sw = sidebar_width(&h);
        assert_eq!(
            sw,
            crate::ui::style::SIDEBAR_DEFAULT_W,
            "at {window_w}pt window width, sidebar must restore to SIDEBAR_DEFAULT_W"
        );
        assert!(
            window_w - sw >= crate::ui::style::SIDEBAR_CONTENT_MIN_W,
            "at {window_w}pt window width, content area ({}) must be >= SIDEBAR_CONTENT_MIN_W",
            window_w - sw
        );
    }
}
