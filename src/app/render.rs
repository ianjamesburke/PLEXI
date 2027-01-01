//! The part of a frame that serves everything but the picture, then the
//! toolbar, sidebar and panes.

use super::{ClickFlash, PlexiApp};
use crate::host::keys::Direction;
use crate::platform::frame_diag::{self, RepaintCause};
use crate::platform::logging::{mark_ui_phase, time_drain, UiPhase};
use crate::render::terminal_pane::TerminalInput;
use crate::spatial::tiling::{PaneViewport, PlexiBehavior, TabBarAction};
use crate::ui::style;
use egui::{Stroke, StrokeKind};
use egui_tiles::Tile;
use plexi_host_model::model::PaneId;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long a clicked pane's outline stays bright.
const FLASH_DUR: f32 = 0.4;
const FLASH_TAU: f32 = 0.10;
const SWAP_ANIM: Duration = Duration::from_millis(160);
const EDGE_PULSE: Duration = Duration::from_millis(120);

fn update_check_due(last_update_check: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_update_check) >= crate::cli::updater::CHECK_INTERVAL
}

/// How long changes to the workspace collect before they are saved, so a drag
/// or a burst of new panes is one save.
pub(crate) const WORKSPACE_SAVE_DEBOUNCE_MS: u64 = 1_000;

/// How long after a failed save the next try waits.
const WORKSPACE_SAVE_RETRY: Duration = Duration::from_secs(30);

fn workspace_save_due(last: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last) >= Duration::from_millis(WORKSPACE_SAVE_DEBOUNCE_MS)
}

impl PlexiApp {
    /// Everything a frame does before drawing that is not input: folders
    /// opened from outside, CLI requests, terminal output, updates and saving.
    /// Runs even while the window is hidden.
    pub(super) fn update_preamble(&mut self, drag_active: bool) {
        mark_ui_phase(&self.ui_phase, UiPhase::PreambleAdoptedContext);
        if let Some(path) = crate::config::take_adopted_context_path() {
            log::info!("adopted context path: {}", path.display());
            self.new_context_at_path(path);
            self.mark_workspace_dirty();
        }
        #[cfg(target_os = "macos")]
        {
            mark_ui_phase(&self.ui_phase, UiPhase::PreambleFinderService);
            for path in time_drain("finder_service::drain", crate::platform::finder_service::drain)
            {
                log::info!("finder_service: opening context for {}", path.display());
                self.new_context_at_path(path);
                self.mark_workspace_dirty();
            }
        }
        let now = Instant::now();
        if now.saturating_duration_since(self.last_activity_tick) >= Duration::from_secs(1) {
            self.last_activity_tick = now;
            mark_ui_phase(&self.ui_phase, UiPhase::PreambleTerminalActivity);
            time_drain("tick_terminal_activity", || self.tick_terminal_activity());
            mark_ui_phase(&self.ui_phase, UiPhase::PreambleUpdateCheck);
            if update_check_due(self.last_update_check, now)
                && !crate::cli::updater::update_cache_fresh(&crate::config::config_dir())
            {
                log::info!("update check: scheduling periodic re-check");
                self.start_update_check(crate::host::update_status::CheckMode::Scheduled);
                self.last_update_check = now;
            }
        }
        mark_ui_phase(&self.ui_phase, UiPhase::PreambleRequests);
        time_drain("drain_requests", || self.drain_requests());
        if let Some((reply, restart)) = self.quit_coordinator.take_host_stop() {
            super::quit::trace("host_stop_received");
            self.request_host_stop(reply, restart);
            return;
        }
        self.drain_update_events();
        if self.quit_coordinator.take_update_restart() {
            super::quit::trace("update_restart_received");
            self.ask_then_quit(super::quit::ExitReason::UpdateRestart);
            return;
        }
        self.save_workspace_if_due(drag_active);
        mark_ui_phase(&self.ui_phase, UiPhase::PreamblePtyEvents);
        time_drain("drain_pty_events", || self.drain_pty_events());
        mark_ui_phase(&self.ui_phase, UiPhase::PreambleFocusSync);
        self.record_focused_pane_memory();
        self.sync_dialog_focus();
    }

    /// Save a changed workspace once the changes settle. A drag changes it
    /// every frame, so its save waits for the end of the drag.
    fn save_workspace_if_due(&mut self, drag_active: bool) {
        let now = Instant::now();
        if self.quit_coordinator.is_active()
            || !self.workspace_dirty
            || drag_active
            || !workspace_save_due(self.last_workspace_save, now)
            || self.workspace_save_retry_at.is_some_and(|at| now < at)
        {
            return;
        }
        if self.save_workspace_now() {
            self.workspace_dirty = false;
            self.workspace_save_retry_at = None;
        } else {
            self.workspace_save_retry_at = Some(now + WORKSPACE_SAVE_RETRY);
            self.schedule_workspace_save_wake(WORKSPACE_SAVE_RETRY);
        }
        self.last_workspace_save = now;
    }

    /// Draw the toolbar, the sidebar, the panes and the notices over them.
    pub(super) fn render_panels(
        &mut self,
        ui: &mut egui::Ui,
        focused_terminal_input: Option<TerminalInput>,
    ) {
        let ctx = ui.ctx().clone();
        // macOS reserves the window buttons' area in its own points, without
        // Plexi's zoom.
        let safe_area = crate::platform::titlebar::logical_safe_area(&ctx);
        egui::Panel::top("toolbar")
            .exact_size(crate::platform::titlebar::toolbar_height(&ctx))
            .frame(
                egui::Frame::new()
                    .fill(self.colors.bg_toolbar)
                    .inner_margin(egui::Margin {
                        left: 0,
                        right: 8,
                        top: 4,
                        bottom: 4,
                    }),
            )
            .show_inside(ui, |ui| {
                let mut row = ui.max_rect();
                row.min.x = (row.min.x + safe_area.x).min(row.max.x);
                ui.scope_builder(egui::UiBuilder::new().max_rect(row), |ui| {
                    ui.set_clip_rect(ui.clip_rect().intersect(row));
                    crate::platform::ui_profile::time("toolbar", || self.draw_toolbar(ui));
                });
            });
        egui::Panel::top("toolbar_sep")
            .exact_size(1.0)
            .frame(egui::Frame::new().fill(self.colors.border))
            .show_inside(ui, |_ui| {});
        if self.sidebar_visible {
            self.show_sidebar_panel(ui);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(self.colors.bg_darkest)
                    .inner_margin(egui::Margin::same(4)),
            )
            .show_inside(ui, |ui| {
                let window = &self.windows[self.active_window];
                if window.panes.is_empty() || window.tree.root.is_none() {
                    self.draw_welcome_screen(ui);
                } else {
                    self.draw_window(ui, focused_terminal_input);
                }
            });

        self.draw_config_notice(&ctx);
        if self.confirm_quit() && self.quit_coordinator.keyboard_presses() > 0 {
            if self.keyboard_quit_timed_out(Instant::now()) {
                self.reset_keyboard_quit_confirmation();
            } else {
                self.draw_quit_confirm_overlay(&ctx);
                // So the toast also goes away by itself.
                frame_diag::note(RepaintCause::QuitConfirm);
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
    }

    /// Draw the active window's panes, then act on what was clicked.
    fn draw_window(&mut self, ui: &mut egui::Ui, focused_terminal_input: Option<TerminalInput>) {
        let pointer_admitted = self.focus_stack.press_owner().is_none();
        let owner_pane = self.visual_owner_pane();
        let canvas = ui.available_rect_before_wrap();
        let painter = ui.painter().with_clip_rect(canvas);
        let drag_cursor_pos = file_drag_position(ui);
        let (hovered_files, modifiers) =
            ui.input(|i| (!i.raw.hovered_files.is_empty(), i.modifiers));
        let unfocused_opacity = self
            .config
            .effects
            .as_ref()
            .map_or(Some(0.75), |effects| effects.unfocused_opacity());

        let window = &mut self.windows[self.active_window];
        let old_focus = window.focused_pane;
        let window_id = window.window_id;
        // Settle before `Tree::ui`, so egui's own simplify finds nothing to do
        // and cannot give a tile a new id under focus.
        window.simplify_and_reconcile();
        #[cfg(debug_assertions)]
        window.assert_focus_invariants();

        let zoomed_pane = window.zoomed_pane;
        let pane_names: HashMap<PaneId, String> = window
            .panes
            .iter()
            .filter_map(|(&id, pane)| Some((id, pane.display_name()?.to_string())))
            .collect();
        let tab_labels = window
            .panes
            .keys()
            .map(|id| {
                let name = pane_names.get(id).map_or("Terminal", String::as_str);
                (*id, name.to_string())
            })
            .collect();
        let mut behavior = PlexiBehavior {
            tab_info: window.compute_tab_info(),
            panes: &mut window.panes,
            theme: self.theme.clone(),
            colors: self.colors,
            tab_labels,
            pane_names,
            zoomed_pane,
            owner_pane,
            focused_terminal_input,
            frame_modifiers: modifiers,
            pointer_admitted,
            drag_cursor_pos: drag_cursor_pos.filter(|_| zoomed_pane.is_none()),
            hovered_files,
            ctrl_held: modifiers.ctrl && cfg!(target_os = "macos"),
            unfocused_opacity,
            pane_gap: self.config.pane_gap.unwrap_or(4.0).clamp(0.0, 20.0),
            pane_corner_radius: self.config.pane_corner_radius,
            pane_title_font_size: self
                .config
                .pane_title_font_size
                .unwrap_or(12.0)
                .clamp(6.0, 32.0),
            resize_now: self.resize_clock.now(),
            new_focused: None,
            close_exited: false,
            tab_action: None,
            resized: false,
            tile_dropped: false,
        };
        ui.scope(|ui| {
            // The dividers behind a zoomed pane must not react to the pointer.
            if zoomed_pane.is_some() {
                ui.disable();
            }
            crate::platform::ui_profile::time("tile_tree_total", || {
                window.tree.ui(&mut behavior, ui);
            });
        });

        // The zoomed pane is drawn by the same path as a tiled one, over the
        // whole canvas.
        let zoomed = zoomed_pane.and_then(|tile| match window.tree.tiles.get(tile) {
            Some(Tile::Pane(pane_id)) => Some((tile, *pane_id)),
            _ => None,
        });
        if let Some((tile, pane_id)) = zoomed {
            let rect = canvas.intersect(ui.clip_rect());
            let mut zoom_ui = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt(("zoomed_pane", pane_id))
                    .max_rect(canvas),
            );
            zoom_ui.set_clip_rect(rect);
            behavior.present_pane(
                &mut zoom_ui,
                tile,
                pane_id,
                PaneViewport {
                    rect,
                    sole_drop_target: true,
                },
            );
        }

        // Outlines go over the panes and their rounded corners.
        let outline_rect = |pane_id: PaneId| match zoomed {
            Some((_, zoomed)) => (zoomed == pane_id).then_some(canvas),
            None => {
                let tile = window.tree.tiles.find_pane(&pane_id)?;
                window.tree.tiles.rect(tile)
            }
        };
        let corner_radius = self.config.pane_corner_radius;
        if let Some((owner, rect)) = owner_pane.and_then(|id| Some((id, outline_rect(id)?))) {
            let boost = self
                .click_flash
                .as_ref()
                .filter(|flash| {
                    flash.window_id == window_id
                        && window.tree.tiles.find_pane(&owner) == Some(flash.tile)
                })
                .map(|flash| flash.started_at.elapsed().as_secs_f32())
                .filter(|elapsed| *elapsed < FLASH_DUR)
                .map_or(0.0, |elapsed| {
                    ui.ctx().request_repaint();
                    (-elapsed / FLASH_TAU).exp()
                });
            painter.rect_stroke(
                rect,
                style::pane_radius(corner_radius, rect),
                Stroke::new(
                    style::PANE_FOCUS_WIDTH,
                    self.colors.accent.gamma_multiply((1.0 + boost).clamp(1.0, 2.0)),
                ),
                StrokeKind::Inside,
            );
        }
        for (&pane_id, _) in behavior.panes.iter().filter(|(_, pane)| pane.failed()) {
            if let Some(rect) = outline_rect(pane_id) {
                style::paint_pane_state_ring(
                    &painter,
                    rect,
                    style::pane_radius(corner_radius, rect),
                    owner_pane == Some(pane_id),
                    self.colors.danger,
                );
            }
        }

        let PlexiBehavior {
            new_focused,
            close_exited,
            tab_action,
            resized,
            tile_dropped,
            ..
        } = behavior;
        // `Tree::ui` can restructure the tree (a dragged tab); repair focus and
        // zoom against the tree it left.
        window.reconcile_stale_tiles();
        if let Some(tile) = new_focused {
            window.navigate_to(tile);
            if new_focused != old_focus {
                self.click_flash = Some(ClickFlash {
                    window_id,
                    tile,
                    started_at: Instant::now(),
                });
                self.push_focus_history(window_id, old_focus);
            }
        }
        if resized || tile_dropped {
            self.mark_workspace_dirty();
        }
        self.draw_pane_motion(ui);

        // A press on something above the panes never reaches a tab.
        match tab_action.filter(|_| pointer_admitted) {
            Some((container, TabBarAction::Switch(idx))) => self.switch_to_tab(container, idx),
            Some((container, TabBarAction::Reorder { from_idx, to_idx }))
                if self.reorder_tab(container, from_idx, to_idx) =>
            {
                self.mark_workspace_dirty();
            }
            Some(_) | None => {}
        }
        if close_exited {
            self.close_focused();
            self.mark_workspace_dirty();
        }
    }

    /// The short highlights after a pane was swapped, or could not move.
    fn draw_pane_motion(&mut self, ui: &egui::Ui) {
        let now = Instant::now();
        self.pane_anims
            .retain(|anim| now.duration_since(anim.started_at) < SWAP_ANIM);
        for anim in &self.pane_anims {
            let t = now.duration_since(anim.started_at).as_secs_f32() / SWAP_ANIM.as_secs_f32();
            let eased = style::ease_out_cubic(t.clamp(0.0, 1.0));
            let rect = egui::Rect {
                min: anim.from.min.lerp(anim.to.min, eased),
                max: anim.from.max.lerp(anim.to.max, eased),
            };
            ui.painter().rect_filled(
                rect,
                style::RADIUS_SMALL,
                self.colors.accent.gamma_multiply(0.25),
            );
            frame_diag::note(RepaintCause::PaneSwapAnim);
            self.ctx.request_repaint();
        }
        let Some(pulse) = &self.edge_pulse else {
            return;
        };
        let elapsed = now.duration_since(pulse.started_at);
        if elapsed >= EDGE_PULSE {
            self.edge_pulse = None;
            return;
        }
        let tiles = &self.windows[self.active_window].tree.tiles;
        if let Some(rect) = tiles.rect(pulse.tile) {
            let edge = match pulse.dir {
                Direction::Left => [rect.left_top(), rect.left_bottom()],
                Direction::Right => [rect.right_top(), rect.right_bottom()],
                Direction::Up => [rect.left_top(), rect.right_top()],
                Direction::Down => [rect.left_bottom(), rect.right_bottom()],
            };
            let alpha = 1.0 - elapsed.as_secs_f32() / EDGE_PULSE.as_secs_f32();
            let stroke = Stroke::new(3.0_f32, self.colors.accent.gamma_multiply(alpha));
            ui.painter().line_segment(edge, stroke);
            frame_diag::note(RepaintCause::EdgePulse);
            self.ctx.request_repaint();
        }
    }
}

/// Where the pointer is during a file drag from Finder. egui gets no pointer
/// events then, so macOS is asked, ten times a second.
#[cfg(target_os = "macos")]
fn file_drag_position(ui: &egui::Ui) -> Option<egui::Pos2> {
    let dragging =
        ui.input(|i| !i.raw.hovered_files.is_empty() || !i.raw.dropped_files.is_empty());
    if !dragging {
        return None;
    }
    frame_diag::note(RepaintCause::FileDragPoll);
    ui.ctx().request_repaint_after(Duration::from_millis(100));
    let app = objc2_app_kit::NSApplication::sharedApplication(
        objc2_foundation::MainThreadMarker::new()?,
    );
    let window = app.keyWindow().or_else(|| app.mainWindow())?;
    let point = window.mouseLocationOutsideOfEventStream();
    let content = ui.ctx().content_rect();
    let scale = ui.ctx().zoom_factor();
    Some(egui::pos2(
        point.x as f32 / scale,
        content.height() - point.y as f32 / scale,
    ))
}

#[cfg(not(target_os = "macos"))]
fn file_drag_position(_ui: &egui::Ui) -> Option<egui::Pos2> {
    None
}

#[cfg(test)]
mod tests {
    use super::{update_check_due, workspace_save_due, WORKSPACE_SAVE_DEBOUNCE_MS};

    #[test]
    fn update_check_due_after_interval() {
        let last = std::time::Instant::now();
        let now = last + crate::cli::updater::CHECK_INTERVAL;

        assert!(update_check_due(last, now));
    }

    #[test]
    fn update_check_not_due_before_interval() {
        let last = std::time::Instant::now();
        let now = last + crate::cli::updater::CHECK_INTERVAL - std::time::Duration::from_secs(1);

        assert!(!update_check_due(last, now));
    }

    #[test]
    fn a_changed_workspace_is_saved_after_the_debounce() {
        let last = std::time::Instant::now();
        let window = std::time::Duration::from_millis(WORKSPACE_SAVE_DEBOUNCE_MS);
        assert!(!workspace_save_due(last, last + window / 2));
        assert!(workspace_save_due(last, last + window));
    }
}
