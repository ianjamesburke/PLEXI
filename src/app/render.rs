//! Rendering helpers extracted from the main `eframe::App::update()` loop.

use super::{ClickFlash, PlexiApp};
use plexi_host_model::model::PaneId;
use crate::spatial::tiling::PlexiBehavior;
use egui::{Stroke, StrokeKind};
use egui_tiles::Tile;
use std::collections::HashMap;

const FLASH_DUR: f32 = 0.4;
const FLASH_TAU: f32 = 0.10;

fn update_check_due(last_update_check: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(last_update_check) >= crate::cli::updater::CHECK_INTERVAL
}

/// Debounce window for `mark_workspace_dirty()` → disk flush. Keeps a burst of
/// workspace-changing calls (drag, resize, rapid pane churn) from each forcing
/// a synchronous save on the UI thread. `pub(crate)` so `mark_workspace_dirty`
/// can schedule its delayed wake at the same interval the flush tick checks.
pub(crate) const WORKSPACE_SAVE_DEBOUNCE_MS: u64 = 1_000;

fn workspace_save_due(last: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(last)
        >= std::time::Duration::from_millis(WORKSPACE_SAVE_DEBOUNCE_MS)
}

impl PlexiApp {
    /// Keep plugin runtime state truthful before serving pane IPC. This lives in
    /// the logic preamble because eframe can skip `ui()` while a host is
    /// minimized or occluded.
    fn poll_plugin_runtime_state(&mut self) {
        for window in &mut self.windows {
            for pane in window.panes.values_mut() {
                if let Some(view_pane) = pane.as_view_mut() {
                    view_pane.runtime.poll_runtime_state();
                }
            }
        }
    }

    /// Early per-frame work that runs before overlay dispatch and panel rendering.
    /// Handles adopted context paths, finder service drains, notification polling,
    /// pane command draining, update channel checks, PTY event draining, and
    /// focus-stack reconciliation.
    pub(super) fn update_preamble(&mut self, ctx: &egui::Context, drag_active: bool) {
        crate::platform::logging::mark_ui_phase(
            &self.ui_phase,
            crate::platform::logging::UiPhase::PreambleAdoptedContext,
        );
        if let Some(ctx_path) = crate::config::take_adopted_context_path() {
            log::info!("adopted context path: {}", ctx_path.display());
            self.new_context_at_path(
                ctx_path,
                crate::broker::pane_authority::GrantSource::DesktopInput,
            );
            self.mark_workspace_dirty();
        }
        #[cfg(target_os = "macos")]
        {
            crate::platform::logging::mark_ui_phase(
                &self.ui_phase,
                crate::platform::logging::UiPhase::PreambleFinderService,
            );
            crate::platform::logging::time_drain("finder_service::drain", || {
                let finder_paths = crate::platform::finder_service::drain();
                if !finder_paths.is_empty() {
                    for path in finder_paths {
                        log::info!("finder_service: opening context for {}", path.display());
                        self.new_context_at_path(
                            path,
                            crate::broker::pane_authority::GrantSource::DesktopInput,
                        );
                    }
                    self.mark_workspace_dirty();
                }
            });
        }
        if self.last_notify_poll.elapsed() >= std::time::Duration::from_secs(1) {
            let now = std::time::Instant::now();
            self.last_notify_poll = now;
            crate::platform::logging::mark_ui_phase(
                &self.ui_phase,
                crate::platform::logging::UiPhase::PreambleSpawnQueue,
            );
            crate::platform::logging::time_drain("drain_spawn_queue", || self.drain_spawn_queue());
            crate::platform::logging::mark_ui_phase(
                &self.ui_phase,
                crate::platform::logging::UiPhase::PreambleTerminalActivity,
            );
            crate::platform::logging::time_drain("tick_terminal_activity", || {
                self.tick_terminal_activity()
            });
            crate::platform::logging::mark_ui_phase(
                &self.ui_phase,
                crate::platform::logging::UiPhase::PreambleScheduler,
            );
            crate::platform::logging::time_drain("tick_scheduler", || self.tick_scheduler());
            crate::platform::logging::mark_ui_phase(
                &self.ui_phase,
                crate::platform::logging::UiPhase::PreambleNotifyTimeouts,
            );
            crate::platform::logging::time_drain("tick_notification_timeouts", || {
                self.tick_notification_timeouts()
            });
            crate::platform::logging::mark_ui_phase(
                &self.ui_phase,
                crate::platform::logging::UiPhase::PreambleUpdateCheck,
            );
            if update_check_due(self.last_update_check, now) {
                let config_dir = crate::config::config_dir();
                if !crate::cli::updater::update_cache_fresh(&config_dir) {
                    log::info!("update check: scheduling periodic re-check");
                    self.start_update_check(crate::host::update_status::CheckMode::Scheduled);
                    self.last_update_check = now;
                }
            }
        }
        crate::platform::logging::mark_ui_phase(
            &self.ui_phase,
            crate::platform::logging::UiPhase::PreambleRuntimePoll,
        );
        crate::platform::logging::time_drain("poll_plugin_runtime_state", || {
            self.poll_plugin_runtime_state()
        });
        crate::platform::logging::mark_ui_phase(
            &self.ui_phase,
            crate::platform::logging::UiPhase::PreamblePaneCmds,
        );
        crate::platform::logging::time_drain("drain_pane_cmd_channel", || {
            self.drain_pane_cmd_channel()
        });
        self.sync_person_waits();
        if let Some((reply, restart)) = self.quit_coordinator.take_host_stop() {
            crate::app::quit::trace("host_stop_received");
            self.request_host_stop(reply, restart);
            return;
        }
        self.drain_update_events();
        self.drain_stray_scan();
        crate::platform::logging::time_drain("refresh_command_palette", || {
            self.refresh_command_palette()
        });
        if self.quit_coordinator.take_update_restart() {
            crate::app::quit::trace("update_restart_received");
            // Plexi starts this quit itself, so it asks about unsaved work and
            // working agents the way Cmd+Q does (stint 1538).
            let reason = crate::app::quit::ExitReason::UpdateRestart;
            if self.prepare_user_quit_for(reason) {
                self.request_quit(reason);
            } else {
                log::info!(
                    "update: restart waits on unsaved work or working agents; the update stays ready"
                );
            }
            return;
        }
        let now = std::time::Instant::now();
        // A drag or window resize dirties the workspace every frame; its
        // synchronous save waits until the gesture has settled.
        if !self.quit_coordinator.is_active()
            && self.workspace_dirty
            && !drag_active
            && workspace_save_due(self.last_workspace_save, now)
            && self
                .workspace_save_retry_at
                .is_none_or(|retry_at| now >= retry_at)
        {
            if self.save_workspace_now() {
                self.workspace_dirty = false;
                self.workspace_save_retry_at = None;
                log::debug!("workspace: debounce flush after churn");
            } else {
                let delay = std::time::Duration::from_secs(30);
                self.workspace_save_retry_at = Some(now + delay);
                self.schedule_workspace_save_wake(delay);
            }
            self.last_workspace_save = now;
        }
        crate::platform::logging::mark_ui_phase(
            &self.ui_phase,
            crate::platform::logging::UiPhase::PreamblePtyEvents,
        );
        crate::platform::logging::time_drain("drain_pty_events", || self.drain_pty_events());

        // Update the global pane context snapshot so that AiQuery dispatches
        // include all open panes in the workspace context (#396).
        crate::platform::logging::mark_ui_phase(
            &self.ui_phase,
            crate::platform::logging::UiPhase::PreambleSnapshot,
        );
        crate::platform::logging::time_drain("update_pane_context_snapshot", || {
            self.update_pane_context_snapshot()
        });
        self.refresh_portal_context_states();

        // Auto-dismiss notifications from the focused pane before reconciling
        // the focus stack so modal state is already correct this frame.
        // Focus stack: reconcile layer state BEFORE any input routing so
        // `input_captured_by_overlay()` answers correctly this frame.
        crate::platform::logging::mark_ui_phase(
            &self.ui_phase,
            crate::platform::logging::UiPhase::PreambleFocusSync,
        );
        self.auto_dismiss_sender_focused_notifications();
        if let Some(pid) = self.focused_pane_id() {
            let active_ctx_id = self.router.active().context_id;
            self.zoom.context_last_pane.insert(active_ctx_id, pid);
        }
        self.sync_attention_queue();
        self.sync_confirm_close_focus();
        self.sync_context_close_focus();
        self.sync_command_palette_focus();
        self.sync_rename_pane_focus();
        self.sync_shortcuts_focus();
        self.sync_context_rename_focus();
        self.sync_text_input_focus();
        self.sync_capability_modal_focus();
        self.sync_event_consent_focus();
        self.sync_raw_wasm_review_focus();
        self.sync_unsaved_changes_focus();

        let _ = ctx; // ctx is unused in the preamble itself; parameter reserved for future use
    }

    /// Recompute cached `ContextState` on every `PortalPane` across all windows.
    /// Runs in `update_preamble` (part of `App::logic`) so portal state stays
    /// truthful even while the window is hidden or a sub-context is in the background.
    pub(crate) fn refresh_portal_context_states(&mut self) {
        let targets: Vec<(usize, PaneId, u64)> = self
            .windows
            .iter()
            .enumerate()
            .flat_map(|(win_idx, win)| {
                win.panes.iter().filter_map(move |(&pid, pane)| {
                    pane.as_portal()
                        .map(|portal| (win_idx, pid, portal.target_context_id))
                })
            })
            .collect();
        for (win_idx, pid, child_ctx_id) in targets {
            let state = crate::host::context_state::compute_context_state(
                child_ctx_id,
                self.router.as_slice(),
                &self.windows,
            );
            if let Some(portal) = self.windows[win_idx]
                .panes
                .get_mut(&pid)
                .and_then(|p| p.as_portal_mut())
            {
                let old_status = portal.context_state.as_ref().map(|s| s.status.clone());
                let new_status = state.status.clone();
                if old_status.as_ref() != Some(&new_status) {
                    log::info!(
                        "portal state change: pane_id={pid} ctx={child_ctx_id} status={:?} panes={} agents={}",
                        new_status,
                        state.pane_count,
                        state.active_agents,
                    );
                }
                portal.context_state = Some(state);
            }
        }
    }

    /// Render the toolbar, toolbar separator, sidebar, central panel, quit overlay,
    /// feature effects, and focus re-request blocks. Called at the end of `update()`
    /// after all overlay dispatch and command draining.
    pub(super) fn render_panels(
        &mut self,
        ui: &mut egui::Ui,
        focused_terminal_input: Option<crate::render::terminal_pane::TerminalInput>,
    ) {
        let ctx = ui.ctx().clone();
        let pointer_admitted = self.focus_stack.press_owner().is_none();
        let widgets_admitted = self.press_owner_was_drawn(&ctx);
        // Taken exactly once by whichever production path renders the focused
        // terminal this frame: the tiling behavior or the zoom overlay.
        let mut focused_terminal_input = focused_terminal_input;
        // The native button area is in macOS points; egui coordinates also
        // include Plexi's zoom, so reserve it in logical points here.
        let safe_area = crate::platform::titlebar::logical_safe_area(&ctx);
        // Toolbar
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

        // Separator line under toolbar
        egui::Panel::top("toolbar_sep")
            .exact_size(1.0)
            .frame(egui::Frame::new().fill(self.colors.border))
            .show_inside(ui, |_ui| {});

        // Zoom path bar (context breadcrumb, column pips)
        self.draw_zoom_path_bar(ui);

        // Sidebar
        if self.sidebar_visible {
            self.show_sidebar_panel(ui);
        }

        // Central panel — terminal tiles (or welcome screen when context is empty)
        egui::CentralPanel::default()
            .frame(egui::Frame {
                fill: self.colors.bg_darkest,
                inner_margin: egui::Margin::same(4),
                outer_margin: egui::Margin::ZERO,
                ..Default::default()
            })
            .show_inside(ui, |ui| {
                if crate::app::card_gallery::enabled() {
                    self.draw_card_gallery(ui);
                    return;
                }
                match self.zoom.level {
                    crate::app::zoom::ZoomLevel::TreeAtlas => {
                        self.draw_tree_atlas_canvas(ui);
                        return;
                    }
                    crate::app::zoom::ZoomLevel::Columns => {}
                }
                let active = self.active_window;
                if self.windows[active].panes.is_empty() || self.windows[active].tree.root.is_none() {
                    self.draw_welcome_screen(ui);
                    return;
                }

                // Build per-pane notification counts before `ctx` mutably borrows
                // `self.windows`. Use the same full visibility predicate as queue
                // selection and the toolbar, including snooze and orphaned-scope
                // handling, so badges cannot advertise different work.
                let notify_counts: std::collections::HashMap<u64, usize> = {
                    let mut counts = std::collections::HashMap::new();
                    for n in &self.pending_notifications {
                        if self.notification_is_visible(n) {
                            *counts.entry(n.sender_pane_id).or_insert(0) += 1;
                        }
                    }
                    counts
                };

                // Capture focus before rendering so we can record a history entry
                // if the user clicks a different pane this frame.
                let canvas_old_focus = self.windows[self.active_window].focused_pane;
                let canvas_old_window_id = self.windows[self.active_window].window_id;

                // Portal panes in the active window — computed once and shared by
                // the preview map and the ContextState refresh below. Most contexts
                // have zero portal panes; when the list is empty ALL portal work
                // below is skipped (#2023).
                let active_win = self.active_window;
                let portal_panes: Vec<(plexi_host_model::model::PaneId, u64)> = self.windows[active_win]
                    .panes
                    .iter()
                    .filter_map(|(pid, p)| p.portal_target().map(|cid| (*pid, cid)))
                    .collect();

                // Build portal preview data before taking the mutable ctx borrow.
                let portal_info: std::collections::HashMap<plexi_host_model::model::PaneId, crate::spatial::tiling::PortalPreview> = {
                    let mut map = std::collections::HashMap::new();
                    for &(pane_id, child_ctx_id) in &portal_panes {
                        let ctx_entry = self.router.iter().find(|c| c.context_id == child_ctx_id);
                        let ctx_name = ctx_entry
                            .map(|c| c.name.to_string())
                            .unwrap_or_else(|| "(deleted)".to_string());
                        let ctx_description = ctx_entry
                            .and_then(|c| c.description.clone())
                            .unwrap_or_default();
                        let pane_count = self.windows.iter()
                            .filter(|w| w.context_id == child_ctx_id)
                            .flat_map(|w| w.panes.values())
                            .filter(|p| !matches!(p, crate::host::pane::Pane::Portal(_)))
                            .count();
                        let notif_count = self.context_notification_count_recursive(child_ctx_id);
                        let active_win_for_child = self.context_active_window.get(&child_ctx_id).copied();
                        let first_win_id_for_child = self.windows.iter()
                            .find(|ww| ww.context_id == child_ctx_id)
                            .map(|ww| ww.window_id);
                        let child_windows: Vec<crate::spatial::tiling::MiniWindow> = self.windows.iter()
                            .filter(|w| w.context_id == child_ctx_id)
                            .filter_map(|w| {
                                let is_active_win = active_win_for_child
                                    .map(|win_id| w.window_id == win_id)
                                    .unwrap_or_else(|| {
                                        first_win_id_for_child.map(|fid| fid == w.window_id).unwrap_or(false)
                                    });
                                let root = w.tree.root?;
                                let leaves = crate::spatial::tiling::compute_minimap_rects(&w.tree.tiles, root);
                                let panes = leaves.iter().map(|(norm_rect, tile_id)| {
                                    let pane_ref = match w.tree.tiles.get(*tile_id) {
                                        Some(egui_tiles::Tile::Pane(pid)) => w.panes.get(pid),
                                        _ => None,
                                    };
                                    let kind = match pane_ref {
                                        Some(p) if p.as_view().is_some_and(|a| a.manifest_id == "text-editor") => {
                                            crate::spatial::tiling::PaneKind::TextEditor
                                        }
                                        Some(p) if p.as_view().is_some() => crate::spatial::tiling::PaneKind::View,
                                        Some(p) if p.as_portal().is_some() => crate::spatial::tiling::PaneKind::Portal,
                                        _ => crate::spatial::tiling::PaneKind::Terminal,
                                    };
                                    let title = pane_ref.and_then(|p| {
                                        p.as_terminal().and_then(|t| t.display_name().map(str::to_string))
                                            .or_else(|| p.as_view().map(|a| a.name.clone()))
                                    });
                                    let focused = is_active_win && w.focused_pane == Some(*tile_id);
                                    let is_exited = pane_ref
                                        .and_then(|p| p.as_terminal())
                                        .is_some_and(|t| t.exited);
                                    let is_error_exit = pane_ref
                                        .and_then(|p| p.as_terminal())
                                        .is_some_and(|t| {
                                            t.exited
                                                && t.exit_status
                                                    .as_ref()
                                                    .is_some_and(|s| s.is_failure())
                                        });
                                    let activity = if is_error_exit {
                                        Some(plexi_protocol::AgentState::Interrupted)
                                    } else {
                                        pane_ref
                                            .and_then(|p| {
                                                p.effective_activity().cloned().or_else(|| {
                                                    p.as_terminal().and_then(|t| {
                                                        t.standby_session.as_ref().map(|_| {
                                                            plexi_protocol::AgentState::NeedsYou
                                                        })
                                                    })
                                                })
                                            })
                                    };
                                    crate::spatial::tiling::MiniPane {
                                        pane_id: pane_ref.map(|pane| pane.id()),
                                        norm_rect: *norm_rect,
                                        kind,
                                        focused,
                                        has_content: true,
                                        title,
                                        active: !is_exited,
                                        activity,
                                        static_health_pip: pane_ref.is_some_and(|pane| pane.static_health_pip()),
                                    }
                                }).collect();
                                Some(crate::spatial::tiling::MiniWindow {
                                    grid_x: w.grid_x,
                                    grid_y: w.grid_y,
                                    panes,
                                })
                            })
                            .collect();
                        let computed_state = crate::host::context_state::compute_context_state(
                            child_ctx_id,
                            self.router.as_slice(),
                            &self.windows,
                        );
                        let existing_state = self.windows[active_win]
                            .panes
                            .get(&pane_id)
                            .and_then(|p| p.as_portal())
                            .and_then(|portal| portal.context_state.as_ref());
                        let effective_state = if child_windows.is_empty()
                            && computed_state.pane_count == 0
                            && matches!(
                                computed_state.status,
                                plexi_protocol::ContextStatus::Idle
                            ) {
                            existing_state.cloned().unwrap_or(computed_state)
                        } else {
                            computed_state
                        };
                        let status_summary = effective_state.status_summary_badge();
                        let status = effective_state.status.clone();
                        let effective_pane_count = if pane_count == 0 {
                            effective_state.pane_count as usize
                        } else {
                            pane_count
                        };
                        let window_count = child_windows.len();
                        map.insert(pane_id, crate::spatial::tiling::PortalPreview {
                            context_name: ctx_name,
                            context_description: ctx_description,
                            pane_count: effective_pane_count,
                            notification_count: notif_count,
                            windows: child_windows,
                            window_count,
                            status,
                            status_summary,
                        });
                    }
                    map
                };

                // Update cached ContextState on portal panes. Recomputed each frame
                // while portal panes exist — child-context state mutates from too
                // many sites to track a generation safely, and a stale preview is a
                // correctness regression while an extra recompute is not (#2023).
                // The whole block (including any Context access) is skipped when
                // the active window has no portal panes.
                crate::platform::ui_profile::time("portal_state", || {
                    for &(pid, child_ctx_id) in &portal_panes {
                        let computed = crate::host::context_state::compute_context_state(
                            child_ctx_id,
                            self.router.as_slice(),
                            &self.windows,
                        );
                        let has_child_windows =
                            self.windows.iter().any(|w| w.context_id == child_ctx_id);
                        if let Some(portal) = self.windows[active_win].panes.get_mut(&pid)
                            .and_then(|p| p.as_portal_mut())
                        {
                            if !has_child_windows
                                && computed.pane_count == 0
                                && matches!(
                                    computed.status,
                                    plexi_protocol::ContextStatus::Idle
                                )
                                && portal.context_state.is_some()
                            {
                                continue;
                            }
                            let old_status = portal.context_state.as_ref().map(|s| s.status.clone());
                            let new_status = computed.status.clone();
                            if old_status.as_ref() != Some(&new_status) {
                                log::info!(
                                    "portal state change: pane_id={pid} ctx={child_ctx_id} status={:?} summary={:?} panes={} agents={}",
                                    new_status,
                                    computed.status_summary_badge(),
                                    computed.pane_count,
                                    computed.active_agents,
                                );
                            }
                            portal.context_state = Some(computed);
                        }
                    }
                });

                // Computed before the mutable borrow of `ctx`. Visual focus
                // follows host pane focus, not OS window focus: a blurred
                // window (Xvfb, another plugin in front) still paints the
                // focused pane at full color, so a waiting line stays the
                // theme warning color. `None` while an overlay owns input,
                // so every pane renders unfocused under a modal. Key routing
                // keeps the OS-focus gate via `input_owner`.
                let owner_pane = self.visual_owner_pane();
                if !ui.input(|i| i.viewport().focused.unwrap_or(true)) {
                    if let Some(pane_id) = owner_pane {
                        let logged_id = egui::Id::new("blurred_visual_owner_logged");
                        let logged: bool = ui.ctx().data(|d| d.get_temp(logged_id).unwrap_or(false));
                        if !logged {
                            log::info!(
                                "pane focus: blurred window keeps pane {pane_id} at full color"
                            );
                            ui.ctx().data_mut(|d| d.insert_temp(logged_id, true));
                        }
                    }
                }

                // Resolved before the mutable borrow of the active window. The
                // explicit context root is a cheap field clone; the cwd-derived
                // fallback stat-walks the filesystem and is TTL-cached (#2023).
                let active_context_root = self.router.active().root.clone();
                let workspace_root = Some(active_context_root.clone());

                // Drag pacing (stint 0510): promote exactly one queued drag
                // sample per pane into this frame's pending-click slot, so a
                // canvas/process/WASM pane sees press → move… → release
                // across consecutive rendered frames, each resolved against
                // that frame's live rect. A pane's already-pending click wins
                // the slot; the drag resumes next frame.
                self.pending_pane_drags.retain(|pane_id, samples| {
                    if !self.pending_pane_clicks.contains_key(pane_id) {
                        if let Some(sample) = samples.pop_front() {
                            self.pending_pane_clicks.insert(*pane_id, sample);
                        }
                    }
                    if samples.is_empty() {
                        false
                    } else {
                        self.ctx.request_repaint();
                        true
                    }
                });

                // Detached before `ctx` aliases `self.windows` so the tiling
                // behavior below can remove this frame's pending click for
                // whichever pane it presents, tiled or zoomed.
                let mut pending_pane_clicks = std::mem::take(&mut self.pending_pane_clicks);

                let child_agent_strips = self.child_agent_strips();
                let pane_lineage = self.pane_lineage();
                let lineage_log_id = egui::Id::new("visible_pane_lineage");
                if ui.ctx().data(|d| d.get_temp::<HashMap<PaneId, String>>(lineage_log_id)).as_ref() != Some(&pane_lineage) {
                    if !pane_lineage.is_empty() {
                        log::info!("pane lineage: visible children={pane_lineage:?}");
                    }
                    ui.ctx().data_mut(|d| d.insert_temp(lineage_log_id, pane_lineage.clone()));
                }
                let focus_painter = ui.painter().clone();
                let right = self.render_conjoined_parent(ui, &mut focused_terminal_input);
                let owner_pane = self.visual_owner_pane();
                let mut child_ui;
                let ui = if let Some(rect) = right {
                    child_ui = ui.new_child(egui::UiBuilder::new().id_salt("conjoined-children").max_rect(rect));
                    child_ui.set_clip_rect(rect);
                    &mut child_ui
                } else { ui };
                let canvas_full_rect = ui.available_rect_before_wrap();
                let ctx = &mut self.windows[self.active_window];

                // Settle before Tree::ui so egui's own simplify at its start is a
                // no-op and cannot re-id a tile under focus mid-frame (stint 1230).
                ctx.simplify_and_reconcile();
                #[cfg(debug_assertions)]
                ctx.assert_focus_invariants();

                let zoomed_pane = ctx.zoomed_pane;
                let tab_info = ctx.compute_tab_info();
                let mut pane_names: HashMap<PaneId, String> = ctx
                    .panes
                    .iter()
                    .filter_map(|(&id, p)| p.as_terminal()?.display_name().map(|n| (id, n.to_string())))
                    .collect();
                let tab_labels: HashMap<PaneId, String> = ctx
                    .panes
                    .iter()
                    .map(|(&id, p)| {
                        let label = if let Some(name) = p.as_terminal().and_then(|t| t.display_name()) {
                            name.to_string()
                        } else {
                            match p {
                                crate::host::pane::Pane::Terminal(_) => "Terminal".to_string(),
                                crate::host::pane::Pane::View(a) => a.name.clone(),
                                crate::host::pane::Pane::Portal(_) => portal_info.get(&id)
                                    .map(|preview| preview.context_name.clone())
                                    .unwrap_or_else(|| "Portal".to_string()),
                            }
                        };
                        let label = if matches!(p, crate::host::pane::Pane::Portal(_)) {
                            // A Portal's header title is its context name; its
                            // lineage lives in the tile's hover tooltip.
                            pane_names.insert(id, label.clone());
                            label
                        } else if let Some(parent) = pane_lineage.get(&id) {
                            let label = format!("↳ {label} · child of {parent}");
                            pane_names.insert(id, label.clone());
                            label
                        } else { label };
                        (id, label)
                    })
                    .collect();

                // When a pane is zoomed, drag targeting is moot (the whole
                // window targets one pane), so skip the unsafe ObjC cursor
                // probe entirely. Otherwise, throttle the repaint to 100ms
                // — 60fps polling of NSApplication APIs from the render
                // loop is wasteful and a candidate cause of the file-drag
                // spinning ball seen in production.
                #[cfg(target_os = "macos")]
                let drag_cursor_pos: Option<egui::Pos2> = if zoomed_pane.is_some() {
                    None
                } else {
                    let has_drag = ui.input(|i| {
                        !i.raw.hovered_files.is_empty() || !i.raw.dropped_files.is_empty()
                    });
                    if has_drag {
                        crate::platform::frame_diag::note(
                            crate::platform::frame_diag::RepaintCause::FileDragPoll,
                        );
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(100));
                        use objc2_app_kit::NSApplication;
                        use objc2_foundation::MainThreadMarker;
                        MainThreadMarker::new()
                            .and_then(|mtm| {
                                let app = NSApplication::sharedApplication(mtm);
                                app.keyWindow().or_else(|| app.mainWindow())
                            })
                            .map(|w| {
                                let p = w.mouseLocationOutsideOfEventStream();
                                let content_height = ui.ctx().content_rect().height();
                                egui::pos2(p.x as f32, content_height - p.y as f32)
                            })
                    } else {
                        None
                    }
                };
                #[cfg(not(target_os = "macos"))]
                let drag_cursor_pos: Option<egui::Pos2> = None;

                // Cache once per frame — used by PlexiBehavior to avoid O(n) ui.input() reads.
                let hovered_files = ui.input(|i| !i.raw.hovered_files.is_empty());

                // Edge-trigger: log the first frame a file drag enters the window (zoomed path).
                // Subsequent frames are silent. Used to pinpoint freeze location in the log.
                if hovered_files && zoomed_pane.is_some() {
                    let hover_id = egui::Id::new("drag_hover_was_active");
                    let was_hovering: bool =
                        ui.ctx().data(|d| d.get_temp(hover_id).unwrap_or(false));
                    if !was_hovering {
                        log::info!("[DRAG] hover: hovered_files became non-empty on zoomed pane");
                    }
                    ui.ctx().data_mut(|d| d.insert_temp(hover_id, true));
                } else {
                    let hover_id = egui::Id::new("drag_hover_was_active");
                    ui.ctx().data_mut(|d| d.insert_temp(hover_id, false));
                }

                // Propagate pre-computed notification counts into each view pane so
                // App runtimes can render the per-pane chrome badge without
                // holding a reference to PlexiApp.
                for pane in ctx.panes.values_mut() {
                    if let Some(view_pane) = pane.as_view_mut() {
                        let count = notify_counts.get(&view_pane.id).copied().unwrap_or(0);
                        view_pane.runtime.set_pending_notification_count(count);
                    }
                }

                let unfocused_opacity =
                    self.config
                        .effects
                        .as_ref()
                        .map_or(Some(0.75), |effects| effects.unfocused_opacity());
                {
                    let ghost_log_id = egui::Id::new("ghost_opacity_logged");
                    let cur = unfocused_opacity.map(|v| (v * 100.0) as u32);
                    let prev: Option<u32> = ui.ctx().data(|d| d.get_temp(ghost_log_id));
                    if prev != cur {
                        if let Some(opacity) = unfocused_opacity {
                            log::info!("[ghost] unfocused pane opacity: {opacity:.2}");
                        } else if prev.is_some() {
                            log::info!("[ghost] disabled");
                        }
                        ui.ctx().data_mut(|d| {
                            if let Some(v) = cur {
                                d.insert_temp(ghost_log_id, v);
                            } else {
                                d.remove_temp::<u32>(ghost_log_id);
                            }
                        });
                    }
                }

                let ctrl_held = ui.input(|i| i.modifiers.ctrl);
                let pane_radius_log = egui::Id::new("pane_corner_radius_logged");
                let pane_radius_setting = self.config.pane_corner_radius.unwrap_or(crate::ui::style::RADIUS_PANE.nw);
                if ui.ctx().data(|d| d.get_temp::<u8>(pane_radius_log)) != Some(pane_radius_setting) {
                    log::info!("pane corner radius: {pane_radius_setting} points");
                    ui.ctx().data_mut(|d| d.insert_temp(pane_radius_log, pane_radius_setting));
                }
                {
                    let overlay_log_id = egui::Id::new("pane_id_overlay_on");
                    let was_held: bool =
                        ui.ctx().data(|d| d.get_temp(overlay_log_id).unwrap_or(false));
                    if was_held != ctrl_held {
                        if ctrl_held {
                            log::info!("[pane-id-overlay] on");
                        } else {
                            log::info!("[pane-id-overlay] off");
                        }
                        ui.ctx().data_mut(|d| d.insert_temp(overlay_log_id, ctrl_held));
                    }
                }

                let approval_waits = ctx
                    .panes
                    .iter()
                    .filter(|(_, pane)| pane.as_view().is_some())
                    .filter_map(|(id, _)| {
                        self.attention_queue
                            .approval_wait_for_pane(*id)
                            .map(|bar| (*id, (bar.id.clone(), bar.summary.clone())))
                    })
                    .collect();
                let mut behavior = PlexiBehavior {
                    panes: &mut ctx.panes,
                    child_agent_strips,
                    pane_lineage,
                    child_agent_dive: None,
                    theme: self.theme.clone(),
                    new_focused: None,
                    clicked: None,
                    close_exited: None,
                    reopen_sealed: None,
                    tab_action: None,
                    tab_info,
                    tab_labels,
                    zoomed_pane,
                    colors: self.colors,
                    pane_names,
                    approval_waits,
                    drag_cursor_pos,
                    hovered_files,
                    workspace_root,
                    context_root: active_context_root,
                    synthetic_input_frame: self.synthetic_input_frame,
                    pointer_admitted,
                    widgets_admitted,
                    unfocused_opacity,
                    portal_info,
                    owner_pane,
                    ctrl_held,
                    pane_gap: self.config.pane_gap.unwrap_or(4.0).clamp(0.0, 20.0),
                    pane_corner_radius: self.config.pane_corner_radius,
                    pane_title_font_size: self.config.pane_title_font_size.unwrap_or(12.0).clamp(6.0, 32.0),
                    portal_zoom_request: None,
                    focused_terminal_input: focused_terminal_input.take(),
                    frame_modifiers: ui.input(|i| i.modifiers),
                    pending_pane_clicks: &mut pending_pane_clicks,
                    off_strip_panes: Default::default(),
                    resize_now: self.resize_clock.now(),
                    strip_layout: None,
                    resized: false,
                    tile_dropped: false,
                };
                log::debug!("[DRAG] tiling: start (zoomed={}, hovered_files={hovered_files})", zoomed_pane.is_some());
                ui.scope(|ui| {
                    // When a pane is zoomed, the resize handles inside egui_tiles' linear
                    // container are still rendered unconditionally. Disabling the UI prevents
                    // their interact() calls from returning hovered/dragged, blocking background
                    // pane resizing while the zoom overlay is active.
                    if zoomed_pane.is_some() {
                        ui.disable();
                    }
                    crate::platform::ui_profile::time("tile_tree_total", || {
                        ctx.tree.ui(&mut behavior, ui);
                    });
                });
                log::debug!("[DRAG] tiling: done");

                // Zoom changes only the viewport: the zoomed pane is presented
                // by the same path as a tiled pane, over the whole canvas, while
                // the tiled tree above painted placeholders. Its focus and state
                // rings below use the same geometry as a tiled pane's.
                let zoom_frame: Option<(PaneId, egui::Rect)> = zoomed_pane.and_then(|zoomed_tile| {
                    let Some(Tile::Pane(pane_id)) = ctx.tree.tiles.get(zoomed_tile) else {
                        return None;
                    };
                    let mut pane_id = *pane_id;
                    let zoom_rect = canvas_full_rect;
                    let clip_rect = zoom_rect.intersect(ui.clip_rect());
                    let mut zoom_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt(("zoomed_pane", pane_id))
                            .max_rect(zoom_rect),
                    );
                    zoom_ui.set_clip_rect(clip_rect);
                    behavior.present_pane(
                        &mut zoom_ui,
                        zoomed_tile,
                        &mut pane_id,
                        crate::spatial::tiling::PaneViewport {
                            hit_rect: clip_rect,
                            clip_rect,
                            sole_drop_target: true,
                        },
                    );
                    if ui.ctx().data(|d| d.get_temp::<PaneId>(egui::Id::new("zoom_presented_pane"))) != Some(pane_id) {
                        log::info!("zoom: presenting pane={pane_id} through the shared pane presentation at {zoom_rect:?}");
                        ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("zoom_presented_pane"), pane_id));
                    }
                    Some((pane_id, zoom_rect))
                });
                if zoom_frame.is_none() {
                    ui.ctx().data_mut(|d| d.remove_temp::<PaneId>(egui::Id::new("zoom_presented_pane")));
                }
                // The frame each pane's rings are painted on: the zoom viewport
                // for the zoomed pane, the tile rect otherwise; none for the
                // placeholders behind a zoom.
                let ring_rect = |pane_id: PaneId| -> Option<egui::Rect> {
                    match zoom_frame {
                        Some((zoomed, rect)) => (zoomed == pane_id).then_some(rect),
                        None => ctx.tree.tiles.find_pane(&pane_id).and_then(|tile| ctx.tree.tiles.rect(tile)),
                    }
                };

                // Paint after the tile contents and their corner masks, clipping to
                // the viewport rather than manufacturing corners at a scroll edge.
                if let Some(owner) = owner_pane {
                    if let Some(tile_id) = ctx.tree.tiles.find_pane(&owner) {
                        if let Some(rect) = ring_rect(owner).filter(|r| r.width() > 0.5 && r.height() > 0.5) {
                            let stroke_color = if let Some(ref flash) = self.click_flash {
                                if flash.window_id == ctx.window_id && flash.tile == tile_id {
                                    let elapsed = flash.started_at.elapsed().as_secs_f32();
                                    if elapsed < FLASH_DUR {
                                        let boost = (-elapsed / FLASH_TAU).exp();
                                        ui.ctx().request_repaint();
                                        self.colors.accent.gamma_multiply((1.0 + boost).clamp(1.0, 2.0))
                                    } else {
                                        self.colors.accent
                                    }
                                } else {
                                    self.colors.accent
                                }
                            } else {
                                self.colors.accent
                            };
                            let stroke = egui::Stroke::new(crate::ui::style::PANE_FOCUS_WIDTH, stroke_color);
                            focus_painter.with_clip_rect(canvas_full_rect).rect_stroke(
                                rect,
                                crate::ui::style::pane_radius(behavior.pane_corner_radius, rect),
                                stroke,
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                }

                if zoomed_pane.is_none() {
                    if let Some(selection) = self.host.pane_selection(ctx.window_id) {
                        for pane in &selection.panes {
                            if let Some(rect) = ctx.tree.tiles.find_pane(pane).and_then(|tile| ctx.tree.tiles.rect(tile)) {
                                let painter = focus_painter.with_clip_rect(canvas_full_rect);
                                let radius = crate::ui::style::pane_radius(behavior.pane_corner_radius, rect);
                                painter.rect_filled(rect, radius, self.colors.accent.gamma_multiply(0.12));
                                painter.rect_stroke(rect, radius, Stroke::new(crate::ui::style::PANE_FOCUS_WIDTH, self.colors.accent), StrokeKind::Inside);
                            }
                        }
                    }
                }

                // State rings are painted after focus, selection, and corner masks so
                // neither a selection wash nor a focus stroke obscures their color.
                {
                    let selected = self.host.pane_selection(ctx.window_id);
                    for (&pane_id, pane) in behavior.panes.iter() {
                        if zoom_frame.is_none() && behavior.off_strip_panes.contains(&pane_id) { continue; }
                        let Some(rect) = ring_rect(pane_id) else { continue; };
                        if !rect.intersects(canvas_full_rect) { continue; }
                        let color = if pane.as_portal().is_some() {
                            behavior.portal_info.get(&pane_id).and_then(|preview| crate::ui::activity::context_status_color(&preview.status, &self.colors))
                        } else {
                            crate::ui::activity::pane_state_color(pane, &self.colors)
                        };
                        if let Some(color) = color {
                            static LOG_PANE_STATE_RING: std::sync::Once = std::sync::Once::new();
                            LOG_PANE_STATE_RING.call_once(|| log::info!("pane chrome: painting state rings inside focus and selection rings"));
                            let outlined = owner_pane == Some(pane_id) || selected.is_some_and(|selection| selection.panes.contains(&pane_id));
                            crate::ui::style::paint_pane_state_ring(&focus_painter.with_clip_rect(canvas_full_rect), rect,
                                crate::ui::style::pane_radius(behavior.pane_corner_radius, rect), outlined, color);
                        }
                    }
                }

                // Expire click_flash once FLASH_DUR has elapsed.
                if let Some(ref flash) = self.click_flash {
                    if flash.started_at.elapsed().as_secs_f32() >= FLASH_DUR {
                        self.click_flash = None;
                    }
                }

                // Extract the frame's pane outputs (tiled and zoomed) so we can
                // call ctx.navigate_to() after behavior is dropped (navigate_to
                // needs &mut ctx but behavior holds &mut ctx.panes).
                let resized = behavior.resized;
                let tile_dropped = behavior.tile_dropped;
                let new_focused = behavior.new_focused;
                let clicked_tile = behavior.clicked;
                let pane_clicked = clicked_tile.is_some();
                if new_focused.is_some() { self.conjoined_parent_focus = None; }
                let should_close_exited = behavior.close_exited.is_some();
                let tab_action = behavior.tab_action.take();
                let portal_zoom = behavior.portal_zoom_request.take();
                let child_agent_dive = behavior.child_agent_dive.take();
                let reopen_sealed = behavior.reopen_sealed.take();

                drop(behavior);
                if tile_dropped {
                    ctx.note_structural_edit();
                }

                // Tree::ui can still restructure the tree (a tab or pane drag);
                // heal focus and zoom against the tree it left (stint 1230).
                ctx.reconcile_stale_tiles();

                // A pointer click on a pane replaces any multi-pane selection
                // with that pane alone (stint 1340); Cmd+Shift+click adds the
                // clicked pane to it instead, like Cmd+Shift+H/J/K/L (stint
                // 1458). File-drag hover also moves focus but leaves the
                // selection.
                let pane_at = |tile: Option<egui_tiles::TileId>| match tile.and_then(|t| ctx.tree.tiles.get(t)) {
                    Some(egui_tiles::Tile::Pane(pane)) => Some(*pane),
                    _ => None,
                };
                let extend = ui.input(|i| i.modifiers.command && i.modifiers.shift);
                let same_window = ctx.window_id == canvas_old_window_id;
                if let (true, true, Some(start), Some(next)) = (extend, same_window, pane_at(canvas_old_focus), pane_at(clicked_tile)) {
                    log::info!("pane_selection: toggled by cmd+shift click window={} pane={next}", ctx.window_id);
                    self.host.toggle_pane_selection(ctx.window_id, start, next);
                    ui.ctx().request_repaint();
                } else if pane_clicked {
                    let window_id = ctx.window_id;
                    if self.host.clear_pane_selection(window_id).is_some() {
                        log::info!("pane_selection: cleared by pane click window={window_id}");
                        ui.ctx().request_repaint();
                    }
                }

                // Apply canvas focus change now that behavior is dropped and
                // ctx is freely borrowable again.
                let clicked_pane_id = new_focused.and_then(|new_tile| {
                    match ctx.tree.tiles.get(new_tile) {
                        Some(egui_tiles::Tile::Pane(pid)) => Some(*pid),
                        _ => None,
                    }
                });
                let canvas_focus_changed = if let Some(new) = new_focused {
                    let changed = Some(new) != canvas_old_focus;
                    ctx.navigate_to(new);
                    changed
                } else {
                    false
                };

                if canvas_focus_changed {
                    if let Some(new_tile) = ctx.focused_pane {
                        let win_id = ctx.window_id;
                        log::info!("focus: canvas click flash → win={win_id} tile={new_tile:?}");
                        self.click_flash = Some(ClickFlash { window_id: win_id, tile: new_tile, started_at: std::time::Instant::now() });
                    }
                }

                if let Some(pid) = clicked_pane_id {
                    // A file drag hovering a pane moves focus but keeps the
                    // selection (stint 1340), so its cursor follows.
                    if !pane_clicked {
                        self.host.set_pane_selection_cursor(ctx.window_id, pid);
                    }
                    self.focus_pane_in_strip(pid);
                }
                if resized {
                    self.mark_workspace_dirty();
                    log::debug!("pane layout: divider resized window={}", self.windows[self.active_window].window_id);
                }

                let context_id = self.router.active().context_id;
                self.ensure_authoritative_strip(context_id);
                let layout = self.active_strip_layout();
                self.publish_strip_layout(context_id, layout);

                // ── Pane swap animation overlays ────────────────────────────────────────
                {
                    let anim_dur = std::time::Duration::from_millis(160);
                    let edge_dur = std::time::Duration::from_millis(120);
                    let now_anim = std::time::Instant::now();

                    self.pane_anims.retain(|a| now_anim.duration_since(a.started_at) < anim_dur);
                    if let Some(ref pulse) = self.edge_pulse {
                        if now_anim.duration_since(pulse.started_at) >= edge_dur {
                            self.edge_pulse = None;
                        }
                    }

                    for anim in &self.pane_anims {
                        let elapsed = now_anim.duration_since(anim.started_at).as_secs_f32();
                        let t = (elapsed / anim_dur.as_secs_f32()).clamp(0.0, 1.0);
                        let t_eased = 1.0 - (1.0 - t).powi(3);
                        let animated_rect = egui::Rect {
                            min: anim.from.min.lerp(anim.to.min, t_eased),
                            max: anim.from.max.lerp(anim.to.max, t_eased),
                        };
                        ui.painter().rect_filled(
                            animated_rect,
                            crate::ui::style::RADIUS_SMALL,
                            self.colors.accent.gamma_multiply(0.25),
                        );
                        crate::platform::frame_diag::note(
                            crate::platform::frame_diag::RepaintCause::PaneSwapAnim,
                        );
                        self.ctx.request_repaint();
                    }

                    if let Some(ref pulse) = self.edge_pulse {
                        if let Some(pane_rect) = self.windows[self.active_window].tree.tiles.rect(pulse.tile) {
                            let elapsed = now_anim.duration_since(pulse.started_at).as_secs_f32();
                            let alpha = (1.0 - elapsed / edge_dur.as_secs_f32()).max(0.0);
                            let edge_color = self.colors.accent.gamma_multiply(alpha);
                            let (p1, p2) = match pulse.dir {
                                crate::host::keys::Direction::Left => (
                                    egui::pos2(pane_rect.left(), pane_rect.top()),
                                    egui::pos2(pane_rect.left(), pane_rect.bottom()),
                                ),
                                crate::host::keys::Direction::Right => (
                                    egui::pos2(pane_rect.right(), pane_rect.top()),
                                    egui::pos2(pane_rect.right(), pane_rect.bottom()),
                                ),
                                crate::host::keys::Direction::Up => (
                                    egui::pos2(pane_rect.left(), pane_rect.top()),
                                    egui::pos2(pane_rect.right(), pane_rect.top()),
                                ),
                                crate::host::keys::Direction::Down => (
                                    egui::pos2(pane_rect.left(), pane_rect.bottom()),
                                    egui::pos2(pane_rect.right(), pane_rect.bottom()),
                                ),
                            };
                            ui.painter().line_segment([p1, p2], egui::Stroke::new(3.0_f32, edge_color));
                            crate::platform::frame_diag::note(
                                crate::platform::frame_diag::RepaintCause::EdgePulse,
                            );
                            self.ctx.request_repaint();
                        }
                    }
                }

                // A press a surface above owned never commits a tab action.
                let tab_action = tab_action.filter(|_| pointer_admitted);
                if let Some((container_tile, action)) = tab_action {
                    match action {
                        crate::spatial::tiling::TabBarAction::Switch(idx) => {
                            self.switch_to_tab(container_tile, idx);
                        }
                        crate::spatial::tiling::TabBarAction::Reorder { from_idx, to_idx } => {
                            if self.reorder_tab(container_tile, from_idx, to_idx) {
                                self.mark_workspace_dirty();
                            }
                        }
                    }
                }

                if should_close_exited {
                    let ctx_id = self.windows[self.active_window].context_id;
                    self.close_focused();
                    // An emptied subcontext collapses entirely — delete it and
                    // zoom back out to the parent, like Cmd+Escape.
                    self.collapse_subcontext_if_empty(ctx_id);
                }

                if let Some(parent) = child_agent_dive { self.dive_into_agent_children(parent); }
                if let Some(sealed) = reopen_sealed {
                    // A new pane is the person's own: only physical input
                    // opens one, never an injected click (stint 1632).
                    if self.synthetic_input_frame {
                        log::info!(
                            "sealed_notice: refused a synthetic request for a new pane beside {sealed}: \
                             only a physical click on the notice opens a pane the person owns"
                        );
                    } else {
                        self.open_pane_beside_sealed(sealed);
                    }
                }

                // Portal double-click zoom — same logic as ToggleZoom on a Portal pane.
                if let Some(child_ctx_id) = portal_zoom {
                    if let Some(ctx_idx) = self.router.position(|c| c.context_id == child_ctx_id) {
                        log::info!("portal double-click: zooming into context_id={child_ctx_id}");
                        let current_ctx_id = self.router.active().context_id;
                        let current_win_id = self.windows[self.active_window].window_id;
                        let focused_tile = self.windows[self.active_window].focused_pane;
                        self.router.push_depth(current_ctx_id, current_win_id, focused_tile);
                        self.switch_workspace(ctx_idx);
                    }
                }

                // Record canvas click focus change in pane history (ctx borrow released above).
                if canvas_focus_changed {
                    self.push_focus_history(canvas_old_window_id, canvas_old_focus);
                }
            });

        // Developer-only host chrome gallery
        self.draw_ui_gallery(&ctx);
        self.draw_plugin_notice(&ctx);
        self.draw_plugin_failure_toasts(&ctx);
        let running = self.running_user_commands();
        self.command_toasts.show(&ctx, &self.colors, &running);

        self.draw_minimap_overlay(&ctx);

        // Command palette, run palette, rename-pane overlay, notification
        // modal, and confirm-close are all drawn by the early input-capture
        // path at the top of `update()` — they own a `FocusKind` and render
        // their own keystrokes before the drain. Drawing again here would
        // double-dispatch Enter/Escape after keys have been drained.
        self.draw_notes_delete_toast(&ctx);
        self.draw_config_notice(&ctx);

        // Quit confirmation overlay
        if self.confirm_quit() && self.quit_coordinator.keyboard_presses() > 0 {
            if self.keyboard_quit_timed_out(std::time::Instant::now()) {
                self.reset_keyboard_quit_confirmation();
            } else {
                self.draw_quit_confirm_overlay(&ctx);
                // Keep repainting so the timeout dismissal fires promptly
                crate::platform::frame_diag::note(
                    crate::platform::frame_diag::RepaintCause::QuitConfirm,
                );
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }

        // Egui focus is NOT touched here: the post-frame reconciler
        // (`reconcile_egui_focus`, called at the end of `update()`) projects
        // the derived input owner onto egui focus for overlays and panes alike
        // (stint 0429).
    }
}

#[cfg(test)]
mod tests {
    use super::update_check_due;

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
}
