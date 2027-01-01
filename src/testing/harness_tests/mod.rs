//! Headless host tests, one file per area. Helpers used by more than one file live here.

use super::*;

/// `plexi pane send --submit` (stint 0583): the host owns the whole
/// type → settle → Enter → confirm sequence, so an agent driving a TUI pane
/// gets one verb with an exit code it can branch on instead of a sleep and a
/// hope. These run against a real PTY because the signals under test are real
/// PTY signals: the quiet window comes from the pane's event stream, and the
/// confirmation comes from the rendered grid.
#[cfg(test)]
// Drives Unix shells and scripts.
#[cfg(unix)]
mod pane_send_submit_tests;
/// Stint 0715: the sidebar's context row used to allocate `available_width`
/// plus one unbudgeted `item_spacing.x`. egui stores a panel's *content* rect
/// as that panel's size, so the overflow was read back as the panel width on
/// the next frame and re-overflowed — a monotonic ramp (+8pt/frame here) that
/// pinned the sidebar at its `size_range` maximum and undid any user resize.
/// The first-run state, exactly one context, is the one that showed it.
#[cfg(test)]
mod sidebar_panel_width_tests;
/// Stint 0719: `TerminalView::ui` asks its backend to resize on every frame,
/// so an in-flight pane-divider or window-edge drag used to run a full PTY
/// `SIGWINCH` plus an alacritty grid reflow for *every* visible terminal on
/// *every* intermediate frame — the reflow cost scales with scrollback, and it
/// runs synchronously inside `App::ui`, which is where the reported drag
/// stutter lives. These tests drive real terminal panes through real frames at
/// changing widths and assert the reflow coalesces to the trailing edge of the
/// drag instead of firing once per frame.
#[cfg(test)]
mod terminal_resize_debounce_tests;
// ── Needs-you API round-trip ─────────────────────────────────────────────────

mod context_creation_tests;
mod frame_scheduling_tests;
mod hidden_window_tests;
#[cfg(test)]
mod host_induced_terminal_output_tests;
mod input_ownership_tests;
mod overlay_focus_tests;
mod pane_close_quit_tests;
mod pane_title_tests;
/// Stint 1261: Esc closes the shortcuts sheet, whatever pane holds focus.
mod shortcuts_sheet_escape_tests;
mod terminal_key_tests;
/// Stint 1507: a terminal that fails to start names its cause in the failing
/// test's output, through the shared test logger rather than a production hook.
mod terminal_spawn_failure_output;
#[cfg(test)]
mod tiled_navigation_frame_tests;
mod window_chrome_tests;
mod workspace_restore_tests;
/// Stint 1481 (d): drops, clicks and tab actions reach a zoomed pane through
/// the shared presentation, and leave the zoom consistent.
mod zoomed_pane_input_tests;

/// Push a second context + window (no PTY dependency) and return its window
/// index. Mirrors the pattern in `plugin::tests::context_tests`, duplicated here
/// since that helper is module-private.
pub(super) fn push_secondary_context(
    h: &mut HostHarness,
    context_id: u64,
    root: &std::path::Path,
) -> usize {
    let win_id = h.app.next_window_id;
    h.app.next_window_id += 1;
    h.app.windows.push(crate::host::context::Window {
        name: String::new(),
        path: root.to_path_buf(),
        tree: egui_tiles::Tree::empty("tool_dispatch_context_b"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: win_id,
        context_id,
    });
    h.app.router.push(crate::host::context::Context {
        name: "context-b".to_string().into(),
        root: root.to_path_buf(),
        description: None,
        context_id,
        parked: false,
    });
    h.app.windows.len() - 1
}



// -- Single-authority input ownership (stint 0429) --------------------------

/// Run one frame with the given input events.
fn frame_with_events(h: &mut HostHarness, events: Vec<egui::Event>) {
    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events,
        ..Default::default()
    });
}

// -- Stint 0456: focused TextInput typing ----------------------------------


// -- stint 0506: notes/editor UX regressions ------------------------------

// -- stint 0627: fullscreen terminal input -----------------------------------










