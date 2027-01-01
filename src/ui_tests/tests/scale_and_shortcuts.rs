use super::*;


/// The narrower case reproduces font-driven grid overflow on macOS too.
/// Keep the original gallery/modal scale matrix unchanged.
#[test]
fn ui_scale_shortcuts_fit_narrow_window() {
    for (width, scale) in [(1440.0, 1.0), (1440.0, 2.0), (1200.0, 2.0)] {
        let mut h = PlexiUiHarness::new_sized_scaled(width, 900.0, scale);
        add_focused_pane(&mut h);
        h.with_app_mut(|app| app.show_shortcuts = true);
        h.run_steps(4);
        let screen = h.with_app(|app| app.ctx.content_rect());
        let rect = ui_scale_area_rect(&h, "shortcuts");
        eprintln!("shortcuts {rect:?}, screen {screen:?} at scale {scale}");
        if std::env::var_os("PLEXI_SHORTCUTS_SCREENSHOTS").is_some() {
            let path = evidence_png!(&format!("_{width}_{scale}"));
            h.save_screenshot(&path).unwrap();
            eprintln!("shortcuts screenshot: {path}");
        }
        assert_inside("shortcuts", scale, rect, screen);
    }
}

/// Stint 1481 (b): in a window too short for it, the shortcuts sheet keeps
/// its body floor (`MODAL_BODY_MIN_H`) instead of collapsing. The floor
/// came with PR #3094; this pins it.
#[test]
fn screenshot_shortcuts_overlay_keeps_its_minimum_height_in_a_tiny_window() {
    let mut h = PlexiUiHarness::new_sized(480.0, 200.0);
    add_focused_pane(&mut h);
    h.with_app_mut(|app| app.show_shortcuts = true);
    h.run_steps(4);
    h.save_screenshot(&evidence_png!()).expect("render failed");
    let ppp = h.with_app(|app| app.ctx.pixels_per_point());
    let area = ui_scale_area_rect(&h, "shortcuts");
    let title = h.harness().get_by_label("Keyboard Shortcuts").rect() / ppp;
    let body = area.max.y - title.max.y;
    assert!(
        body >= crate::ui::style::MODAL_BODY_MIN_H,
        "shortcuts body {body:.1} under its floor {} in a 200 pt window: {area:?}",
        crate::ui::style::MODAL_BODY_MIN_H
    );
}







