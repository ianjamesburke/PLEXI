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

/// Three terminals side by side, so every window-width change changes every
/// terminal's column count — the freeze scales with pane count.
fn three_side_by_side_terminals(h: &mut HostHarness) -> [PaneId; 3] {
    let first = h.add_focused_terminal();
    let second = h
        .app
        .split_focused(false, None, false, false, None)
        .expect("split must create a second terminal");
    let third = h
        .app
        .split_focused(false, None, false, false, None)
        .expect("split must create a third terminal");
    let ctx_id = h.app.router.active().context_id;
    for col_idx in 0..3 {
        h.app.set_column_width_ratio(ctx_id, col_idx, 0.32);
    }
    h.app.focus_pane_in_strip(first);
    [first, second, third]
}

fn commits(h: &mut HostHarness, terminals: &[PaneId]) -> Vec<u64> {
    terminals
        .iter()
        .map(|id| h.terminal_backend(*id).resize_commits())
        .collect()
}

fn grids(h: &mut HostHarness, terminals: &[PaneId]) -> Vec<(u16, u16)> {
    terminals
        .iter()
        .map(|id| h.terminal_backend(*id).committed_grid())
        .collect()
}

const START_WIDTH: f32 = 1280.0;
const DRAG_STEP: f32 = 40.0;

/// One live-resize step apart on the resize clock.
const STEP: Duration = Duration::from_millis(16);

/// Let shell start-up land on the real clock, then hand the terminals to
/// a fixed clock so no assertion depends on how fast this machine runs.
fn settle_baseline(h: &mut HostHarness, width: f32) {
    for _ in 0..4 {
        frame_at_width(h, width);
    }
    std::thread::sleep(Duration::from_millis(400));
    for _ in 0..4 {
        frame_at_width(h, width);
    }
    std::thread::sleep(egui_term::RESIZE_SETTLE + Duration::from_millis(10));
    for _ in 0..4 {
        frame_at_width(h, width);
    }
    h.app.resize_clock.set(Instant::now());
}

fn drag_step(h: &mut HostHarness, width: f32) {
    h.app.resize_clock.advance(STEP);
    frame_at_width(h, width);
}

/// The size holds for the settle period, then one pass commits it.
fn hold_until_settled(h: &mut HostHarness, width: f32) {
    h.app.resize_clock.advance(egui_term::RESIZE_SETTLE);
    frame_at_width(h, width);
    frame_at_width(h, width);
}

fn any_held(h: &mut HostHarness, terminals: &[PaneId]) -> bool {
    let now = h.app.resize_clock.now();
    terminals
        .iter()
        .any(|id| h.terminal_backend(*id).held_resize(now).is_some())
}

/// The core guard: a six-step drag produces one reflow per terminal at the
/// trailing edge, and the terminals then stay put.
#[test]
fn window_drag_coalesces_terminal_reflow_to_the_trailing_edge() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    settle_baseline(&mut h, START_WIDTH);
    let before = commits(&mut h, &terminals);
    let start_grids = grids(&mut h, &terminals);

    const DRAG_FRAMES: u32 = 6;
    for step in 1..=DRAG_FRAMES {
        drag_step(&mut h, START_WIDTH - step as f32 * DRAG_STEP);
    }
    let final_width = START_WIDTH - DRAG_FRAMES as f32 * DRAG_STEP;
    hold_until_settled(&mut h, final_width);

    let after = commits(&mut h, &terminals);
    let end_grids = grids(&mut h, &terminals);
    for (i, id) in terminals.iter().enumerate() {
        assert_eq!(
            after[i] - before[i],
            1,
            "terminal {id} must reflow once for the whole {DRAG_FRAMES}-step drag"
        );
        assert!(
            end_grids[i].0 < start_grids[i].0,
            "terminal {id} lost the trailing-edge commit (start {:?}, end {:?})",
            start_grids[i],
            end_grids[i]
        );
    }

    for _ in 0..6 {
        drag_step(&mut h, final_width);
    }
    assert_eq!(commits(&mut h, &terminals), after, "a stable size reflowed");
    assert_eq!(
        grids(&mut h, &terminals),
        end_grids,
        "a settled grid drifted"
    );
}

/// A long drag must not starve: the max hold keeps the grid tracking a
/// sustained drag at a bounded rate.
#[test]
fn sustained_drag_reflow_is_bounded_and_does_not_starve() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    settle_baseline(&mut h, START_WIDTH);
    let before = commits(&mut h, &terminals);

    const DRAG_FRAMES: u32 = 48;
    for step in 1..=DRAG_FRAMES {
        drag_step(&mut h, START_WIDTH - step as f32 * 10.0);
    }
    let during = commits(&mut h, &terminals);
    let bound =
        (STEP * DRAG_FRAMES).as_millis() as u64 / egui_term::RESIZE_MAX_HOLD.as_millis() as u64 + 1;
    for (i, id) in terminals.iter().enumerate() {
        let reflows = during[i] - before[i];
        assert!(reflows >= 1, "terminal {id} froze at its pre-drag size");
        assert!(
            reflows <= bound,
            "terminal {id} reflowed {reflows} times, max-hold bound {bound}"
        );
    }
}

/// Stint 1700: same-size passes between size steps (stand-ins for
/// PTY-output wakes) do not count as the size having settled.
#[test]
fn same_size_passes_between_drag_steps_do_not_commit_early() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    settle_baseline(&mut h, START_WIDTH);
    let before = commits(&mut h, &terminals);

    const DRAG_FRAMES: u32 = 48;
    for step in 1..=DRAG_FRAMES {
        let width = START_WIDTH - step as f32 * 10.0;
        drag_step(&mut h, width);
        for _ in 0..3 {
            frame_at_width(&mut h, width);
        }
    }
    let bound =
        (STEP * DRAG_FRAMES).as_millis() as u64 / egui_term::RESIZE_MAX_HOLD.as_millis() as u64 + 1;
    let during = commits(&mut h, &terminals);
    for (i, id) in terminals.iter().enumerate() {
        let reflows = during[i] - before[i];
        assert!(
            reflows <= bound,
            "terminal {id} reflowed {reflows} times with same-size passes, \
                 max-hold bound {bound}"
        );
    }
}

/// Run the passes the host scheduled sooner than the next size step can
/// arrive, and count those no shell output woke.
fn scheduled_same_size_passes(h: &mut HostHarness, width: f32) -> u32 {
    let woken_by_shell_output = |h: &HostHarness| {
        h.ctx
            .repaint_causes()
            .iter()
            .any(|cause| cause.file.ends_with("egui_term/src/backend/mod.rs"))
    };
    // egui answers every immediate request with two passes, the second
    // carrying no cause, so the pass after a shell-output wake is shell
    // output's too.
    let mut scheduled = 0;
    let mut after_shell_output = woken_by_shell_output(h);
    for _ in 0..8 {
        if h.last_repaint_delay >= STEP {
            break;
        }
        frame_at_width(h, width);
        let shell = woken_by_shell_output(h);
        if !shell && !after_shell_output {
            scheduled += 1;
        }
        after_shell_output = shell;
    }
    scheduled
}

/// The control for the count: a repaint nothing needed is counted. Shell
/// output can hide it on one step, never on all of them.
#[test]
fn an_unneeded_repaint_during_a_drag_is_counted() {
    let mut h = HostHarness::new();
    three_side_by_side_terminals(&mut h);
    settle_baseline(&mut h, START_WIDTH);
    let counted = (1..=8).any(|step| {
        let width = START_WIDTH - step as f32 * 20.0;
        h.ctx.request_repaint();
        drag_step(&mut h, width);
        scheduled_same_size_passes(&mut h, width) > 0
    });
    assert!(counted, "an immediate same-size repaint went unnoticed");
}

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

/// Stint 1224: a held terminal resize schedules no immediate same-size
/// repaint. After a pass at a new size the host must not ask for another
/// pass sooner than the next size step can arrive. Shell output is content
/// and still repaints at once, so passes woken by a PTY reader are not
/// counted; the cursor blink is off so its timer cannot land between steps.
#[test]
fn held_resize_schedules_no_immediate_same_size_repaint() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    for id in terminals {
        let widget_id = egui_term::terminal_widget_id(id);
        h.ctx.data_mut(|data| {
            let mut state = data
                .get_temp::<egui_term::TerminalViewState>(widget_id)
                .unwrap_or_default();
            state.set_cursor_blink_enabled(false);
            data.insert_temp(widget_id, state);
        });
    }
    settle_baseline(&mut h, START_WIDTH);
    let start_grids = grids(&mut h, &terminals);
    let mut scheduled_repaints_per_step = Vec::new();
    let mut width = START_WIDTH;
    for step in 1..=24 {
        width = START_WIDTH - step as f32 * 20.0;
        drag_step(&mut h, width);
        scheduled_repaints_per_step.push(scheduled_same_size_passes(&mut h, width));
    }
    assert!(
        scheduled_repaints_per_step.iter().all(|&extra| extra == 0),
        "same-size repaints the host scheduled after each drag step: \
             {scheduled_repaints_per_step:?}"
    );
    // The drag ends: the passes the host scheduled commit the final grid
    // with no further input.
    let mut settle_passes = 0;
    while h.last_repaint_delay < Duration::from_secs(1) && settle_passes < 20 {
        h.app.resize_clock.advance(h.last_repaint_delay);
        frame_at_width(&mut h, width);
        settle_passes += 1;
    }
    let end_grids = grids(&mut h, &terminals);
    for (i, id) in terminals.iter().enumerate() {
        assert!(
            end_grids[i].0 < start_grids[i].0,
            "terminal {id} kept {:?} after the drag ended (started {:?})",
            end_grids[i],
            start_grids[i]
        );
    }
    assert_final_grids(&mut h, &terminals, width);
}

/// The grids an identical layout settles on when it starts at `width`.
fn reference_grids(width: f32) -> Vec<(u16, u16)> {
    let mut reference = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut reference);
    settle_baseline(&mut reference, width);
    grids(&mut reference, &terminals)
}

/// Each terminal holds exactly the grid an identical layout settles on
/// when it starts at `width`, before any further pass runs, and further
/// passes at that size commit nothing.
fn assert_final_grids(h: &mut HostHarness, terminals: &[PaneId], width: f32) {
    let expected = reference_grids(width);
    assert_eq!(grids(h, terminals), expected, "stale final grid");
    let commits_before = commits(h, terminals);
    for _ in 0..4 {
        frame_at_width(h, width);
    }
    assert_eq!(grids(h, terminals), expected, "final grid drifted");
    assert_eq!(commits(h, terminals), commits_before, "late reflow");
}

/// Drag, stop with a size held, and run `stop_painting` before the wake.
fn drag_then(h: &mut HostHarness, terminals: &[PaneId]) -> f32 {
    settle_baseline(h, START_WIDTH);
    let mut width = START_WIDTH;
    for step in 1..=6 {
        width = START_WIDTH - step as f32 * DRAG_STEP;
        drag_step(h, width);
    }
    assert!(
        any_held(h, terminals),
        "the drag must end with a held resize for this test to mean anything"
    );
    width
}

/// Only the passes the host itself scheduled run, on the resize clock.
fn run_scheduled_passes(h: &mut HostHarness, pass: impl Fn(&mut HostHarness)) {
    for _ in 0..200 {
        if h.last_repaint_delay >= Duration::from_secs(1) {
            return;
        }
        h.app.resize_clock.advance(h.last_repaint_delay);
        pass(h);
    }
}

fn backend_of(h: &mut HostHarness, id: PaneId) -> &mut egui_term::TerminalBackend {
    &mut h.app.windows[0]
        .panes
        .get_mut(&id)
        .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
        .expect("live terminal")
        .backend
}

/// The terminals that stopped painting end on their last observed grid,
/// with nothing held.
fn assert_unpainted_converged(
    h: &mut HostHarness,
    terminals: &[PaneId],
    unpainted: &[usize],
    width: f32,
) {
    let expected = reference_grids(width);
    let now = h.app.resize_clock.now();
    for &i in unpainted {
        let backend = backend_of(h, terminals[i]);
        assert_eq!(backend.held_resize(now), None, "terminal {i} still held");
        assert_eq!(
            backend.committed_grid(),
            expected[i],
            "terminal {i} is stale"
        );
    }
}

/// Codex round 3 on PR 3280: the window is covered after the last size
/// step and before the settle wake. `App::ui` never runs again, so logic
/// must commit every terminal's recorded size.
#[test]
fn occlusion_before_the_settle_wake_still_commits_every_final_grid() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    let width = drag_then(&mut h, &terminals);
    h.app.resize_clock.advance(STEP);
    h.hidden_frame();
    run_scheduled_passes(&mut h, |h| {
        h.hidden_frame();
    });
    assert_unpainted_converged(&mut h, &terminals, &[0, 1, 2], width);
    // Codex round 5: with the commit done, an idle hidden host stops
    // waking. This panics if a pass keeps scheduling another.
    h.run_scheduled_hidden_frames(60);
    assert_final_grids(&mut h, &terminals, width);
}

/// Codex round 4: an overlay moves the live terminal into
/// `overlay_replaced`, where it is no longer a top-level terminal.
#[test]
fn overlay_before_the_settle_wake_still_commits_the_covered_grid() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    let width = drag_then(&mut h, &terminals);
    h.focus_pane(terminals[0]);
    h.app
        .launch_view_by_id_with_layout("text-editor", Some("overlay".into()), &[], None)
        .expect("overlay launch");
    assert!(h.app.windows[0].panes[&terminals[0]]
        .as_terminal()
        .is_none());
    frame_at_width(&mut h, width);
    run_scheduled_passes(&mut h, |h| frame_at_width(h, width));
    assert_unpainted_converged(&mut h, &terminals, &[0], width);
}

#[test]
fn zoom_before_the_settle_wake_still_commits_the_hidden_grids() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    let width = drag_then(&mut h, &terminals);
    h.focus_pane(terminals[1]);
    let tile = h.app.windows[0].focused_pane.expect("focused tile");
    h.app.windows[0].zoom_to(tile);
    frame_at_width(&mut h, width);
    run_scheduled_passes(&mut h, |h| frame_at_width(h, width));
    assert_unpainted_converged(&mut h, &terminals, &[0, 2], width);
}

#[test]
fn tab_switch_before_the_settle_wake_still_commits_the_hidden_grid() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    let width = drag_then(&mut h, &terminals);
    h.focus_pane(terminals[0]);
    h.app
        .launch_view_by_id_with_layout("text-editor", Some("tab".into()), &[], None)
        .expect("tab launch");
    frame_at_width(&mut h, width);
    run_scheduled_passes(&mut h, |h| frame_at_width(h, width));
    assert_unpainted_converged(&mut h, &terminals, &[0], width);
}

#[test]
fn context_switch_before_the_settle_wake_still_commits_every_grid() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    let width = drag_then(&mut h, &terminals);
    let context = h.app.create_context_without_pty("elsewhere", None);
    let index = h
        .app
        .router
        .position(|c| c.context_id == context)
        .expect("new context");
    h.app.switch_workspace(index);
    assert_ne!(
        h.app.windows[h.app.active_window].context_id,
        h.app.windows[0].context_id
    );
    frame_at_width(&mut h, width);
    run_scheduled_passes(&mut h, |h| frame_at_width(h, width));
    assert_unpainted_converged(&mut h, &terminals, &[0, 1, 2], width);
}

/// A long drag reflows at most one terminal per pass, each within the max
/// hold, and never saves the workspace mid-gesture.
#[test]
fn long_drag_reflows_one_terminal_per_frame_within_the_cap() {
    const FRAMES: u64 = 120;
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    settle_baseline(&mut h, START_WIDTH);
    let before = commits(&mut h, &terminals);
    let save_before = h.app.last_workspace_save;
    h.app.last_workspace_save = save_before - Duration::from_secs(5);
    let old_save = h.app.last_workspace_save;
    h.app.workspace_dirty = true;
    let mut previous = before.clone();
    for frame in 0..FRAMES {
        drag_step(&mut h, START_WIDTH - (frame % 60 + 1) as f32 * 8.0);
        let current = commits(&mut h, &terminals);
        let on_frame: u64 = current.iter().zip(&previous).map(|(a, b)| a - b).sum();
        assert!(
            on_frame <= 1,
            "frame {frame} reflowed {on_frame} terminals at once"
        );
        assert_eq!(
            h.app.last_workspace_save, old_save,
            "workspace saved mid-drag on frame {frame}"
        );
        previous = current;
    }
    let bound = (STEP * FRAMES as u32).as_millis() as u64
        / egui_term::RESIZE_MAX_HOLD.as_millis() as u64
        + 1;
    let per_terminal: Vec<u64> = previous.iter().zip(&before).map(|(a, b)| a - b).collect();
    for (id, reflows) in terminals.iter().zip(&per_terminal) {
        assert!(
            *reflows >= 1 && *reflows <= bound,
            "terminal {id} reflowed {reflows} times, bound {bound} (all: {per_terminal:?})"
        );
    }
}

/// With more continuously resizing terminals than the max hold has
/// frames, the reflow goes to the terminal held longest, so none starves.
#[test]
fn long_drag_gives_every_terminal_mid_drag_reflows() {
    const TERMINALS: usize = 9;
    const FRAMES: u32 = 120;
    const WIDTH: f32 = 2400.0;
    const START_HEIGHT: f32 = 10_400.0;
    const HEIGHT_STEP: f32 = 80.0;
    let frame_at_height = |h: &mut HostHarness, height: f32| {
        h.frame(RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(WIDTH, height),
            )),
            ..Default::default()
        });
    };
    let mut h = HostHarness::new();
    let mut terminals = vec![h.add_focused_terminal()];
    for _ in 1..TERMINALS {
        terminals.push(
            h.app
                .split_focused(false, None, false, false, None)
                .expect("split must create another terminal"),
        );
    }
    let ctx_id = h.app.router.active().context_id;
    for col_idx in 0..TERMINALS {
        h.app.set_column_width_ratio(ctx_id, col_idx, 0.105);
    }
    for _ in 0..4 {
        frame_at_height(&mut h, START_HEIGHT);
    }
    std::thread::sleep(Duration::from_millis(400));
    for _ in 0..4 {
        frame_at_height(&mut h, START_HEIGHT);
    }
    std::thread::sleep(egui_term::RESIZE_SETTLE + Duration::from_millis(10));
    for _ in 0..4 {
        frame_at_height(&mut h, START_HEIGHT);
    }
    h.app.resize_clock.set(Instant::now());
    let before = commits(&mut h, &terminals);
    let mut previous = before.clone();
    for frame in 0..FRAMES {
        h.app.resize_clock.advance(STEP);
        frame_at_height(&mut h, START_HEIGHT - (frame + 1) as f32 * HEIGHT_STEP);
        let current = commits(&mut h, &terminals);
        let on_frame: u64 = current.iter().zip(&previous).map(|(a, b)| a - b).sum();
        assert!(
            on_frame <= 1,
            "frame {frame} reflowed {on_frame} terminals at once"
        );
        previous = current;
    }
    let per_terminal: Vec<u64> = previous.iter().zip(&before).map(|(a, b)| a - b).collect();
    // Fair share: one reflow per frame shared by nine terminals.
    let fair = u64::from(FRAMES) / TERMINALS as u64;
    for (id, reflows) in terminals.iter().zip(&per_terminal) {
        assert!(
            *reflows + 2 >= fair,
            "terminal {id} reflowed {reflows} times across {FRAMES} drag frames, \
                 fair share {fair} (all: {per_terminal:?})"
        );
    }
}

/// A single size change lands once the settle period has passed, and the
/// wake that delivers it is one the host scheduled itself.
#[test]
fn single_step_resize_commits_after_the_settle() {
    let mut h = HostHarness::new();
    let terminals = three_side_by_side_terminals(&mut h);
    settle_baseline(&mut h, START_WIDTH);
    let before = commits(&mut h, &terminals);
    let start_grids = grids(&mut h, &terminals);

    drag_step(&mut h, START_WIDTH - 200.0);
    assert!(
        h.last_repaint_delay <= egui_term::RESIZE_SETTLE + Duration::from_millis(20),
        "the held size must schedule its own commit, got {:?}",
        h.last_repaint_delay
    );
    hold_until_settled(&mut h, START_WIDTH - 200.0);

    let after = commits(&mut h, &terminals);
    let end_grids = grids(&mut h, &terminals);
    for (i, id) in terminals.iter().enumerate() {
        assert_eq!(after[i] - before[i], 1, "terminal {id} must commit once");
        assert!(
            end_grids[i].0 < start_grids[i].0,
            "terminal {id} must be narrower after the step (start {:?}, end {:?})",
            start_grids[i],
            end_grids[i]
        );
    }
}
