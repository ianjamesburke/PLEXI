use super::*;
use std::time::{Duration, Instant};

/// Run one frame with the host window at `width`. A drag is simulated as a
/// sequence of these: each frame a slightly different window size, exactly
/// as winit reports a live resize.
fn frame_at_width(h: &mut HostHarness, width: f32) {
    h.frame(RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(width, 800.0),
        )),
        ..Default::default()
    });
}




const START_WIDTH: f32 = 1280.0;
const DRAG_STEP: f32 = 40.0;











/// Stint 2253: the wake that ends a drag runs on the resize clock, as the
/// terminal settle does. On the system clock, a slow step let it fall due
/// inside a drag whose clock had not moved.
#[test]
fn the_drag_end_wake_follows_the_resize_clock() {
    let hold = crate::platform::ui_profile::RESIZE_GESTURE_HOLD;
    let mut h = HostHarness::new();
    h.app.resize_clock.set(Instant::now());
    frame_at_width(&mut h, START_WIDTH);
    frame_at_width(&mut h, START_WIDTH - DRAG_STEP);
    std::thread::sleep(hold);
    frame_at_width(&mut h, START_WIDTH - DRAG_STEP);
    let delay = h.last_repaint_delay;
    assert!(
        delay.abs_diff(hold) < Duration::from_millis(1),
        "the drag has {hold:?} left, the host waits {delay:?}"
    );
    h.app.resize_clock.advance(hold);
    frame_at_width(&mut h, START_WIDTH - DRAG_STEP);
    assert!(h.last_repaint_delay > hold, "{:?}", h.last_repaint_delay);
}















