//! Which dialog has the keyboard, the history of focused panes, and applying
//! a changed configuration.

use super::PlexiApp;

/// The dialogs that take the keyboard from the panes. The focus stack orders
/// the open ones; its top owns input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FocusKind {
    /// "Close pane?" and the quit questions.
    ConfirmClose,
    CommandPalette,
    RenamePane,
    ContextRename,
    ContextDescription,
    /// The context folder field.
    TextInput,
    ContextCloseConfirm,
    Changelog,
    Shortcuts,
}

impl FocusKind {
    /// Stable name for logs.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ConfirmClose => "confirm_close",
            Self::CommandPalette => "command_palette",
            Self::RenamePane => "rename_pane",
            Self::ContextRename => "context_rename",
            Self::ContextDescription => "context_description",
            Self::TextInput => "text_input",
            Self::ContextCloseConfirm => "context_close_confirm",
            Self::Changelog => "changelog",
            Self::Shortcuts => "shortcuts",
        }
    }
}

/// The pane a "Close pane?" dialog is about (stint 1491).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloseConfirmTarget {
    pub pane: u64,
    /// The pane's name as the dialog shows it.
    pub label: String,
    /// The close key is tied to focus. A click is tied to its pane.
    pub focus_bound: bool,
}

/// State for the context-close confirmation dialog.
#[derive(Clone, Debug)]
pub(crate) struct ContextCloseState {
    pub context_id: u64,
    pub context_name: String,
    /// The name of every terminal that will close.
    pub items: Vec<String>,
}

impl PlexiApp {
    /// True when a dialog owns the keyboard.
    pub(crate) fn input_captured_by_overlay(&self) -> bool {
        self.overlay_surface().is_some()
    }

    /// Make the focus stack match the dialogs that are open. Dialogs open and
    /// close from many places; the stack follows their state every frame.
    pub(crate) fn sync_dialog_focus(&mut self) {
        self.dismiss_close_dialog_for_gone_pane();
        let rename_invalid = self.context_rename.as_ref().is_some_and(|edit| {
            self.router.active().context_id != edit.origin_id
                || !self
                    .router
                    .iter()
                    .any(|c| c.context_id == edit.target_id && !c.parked)
        });
        if rename_invalid {
            self.cancel_context_rename("context changed or unavailable");
        }
        for (kind, open) in [
            (FocusKind::CommandPalette, self.palette.is_some()),
            (FocusKind::RenamePane, self.renaming_pane.is_some()),
            (FocusKind::ContextRename, self.context_rename.is_some()),
            (FocusKind::ContextDescription, self.editing_description.is_some()),
            (FocusKind::TextInput, self.text_overlay.is_some()),
            (FocusKind::Changelog, self.show_changelog),
            (FocusKind::Shortcuts, self.show_shortcuts),
            (FocusKind::ContextCloseConfirm, self.pending_context_close.is_some()),
            (FocusKind::ConfirmClose, self.confirm_close_wanted()),
        ] {
            let listed = self.focus_stack.contains(&kind);
            if open && !listed {
                log::info!("focus: {} opened", kind.name());
                self.focus_stack.open(kind, None);
            } else if !open && listed {
                log::info!("focus: {} closed", kind.name());
                self.focus_stack.dismiss(kind);
            }
        }
    }

    /// Read `confirm_quit` from the config tunnel. Defaults to `true` so
    /// users get the safer triple-tap behavior unless they explicitly opt out.
    pub(crate) fn confirm_quit(&self) -> bool {
        self.config.confirm_quit.unwrap_or(true)
    }

    /// Read `confirm_close` from the config tunnel. Defaults to `false` so
    /// pane close is instant unless the user explicitly enables the dialog.
    pub(crate) fn confirm_close(&self) -> bool {
        self.config.confirm_close.unwrap_or(false)
    }

    pub(crate) fn push_focus_history(
        &mut self,
        window_id: u64,
        old_focus: Option<egui_tiles::TileId>,
    ) {
        if self.navigating_history {
            return;
        }
        let Some(tile_id) = old_focus else { return };
        self.pane_focus_history.push((window_id, tile_id));
        if self.pane_focus_history.len() > self.focus_history_depth {
            self.pane_focus_history.remove(0);
        }
        self.pane_focus_future.clear();
        log::info!(
            "focus_history: recorded window={window_id} tile={tile_id:?} history_len={}",
            self.pane_focus_history.len()
        );
    }

    /// Step backward through pane focus history (Cmd+[).
    /// Skips stale entries where the window or tile no longer exists.
    pub(crate) fn step_focus_history_back(&mut self) {
        self.navigating_history = true;
        loop {
            let Some((window_id, tile_id)) = self.pane_focus_history.pop() else {
                log::info!("focus_history: back exhausted");
                self.navigating_history = false;
                return;
            };
            let window_idx = self.windows.iter().position(|w| w.window_id == window_id);
            let Some(idx) = window_idx else {
                log::info!("focus_history: skipping stale entry window={window_id} tile={tile_id:?} (window gone)");
                continue;
            };
            if self.windows[idx].tree.tiles.get(tile_id).is_none() {
                log::info!("focus_history: skipping stale entry window={window_id} tile={tile_id:?} (tile gone)");
                continue;
            };
            let ctx_id = self.windows[idx].context_id;
            self.remember_outgoing_context_window(ctx_id);

            // Save current focus to future stack before navigating.
            let current_window_id = self.windows[self.active_window].window_id;
            if let Some(current_tile) = self.windows[self.active_window].focused_pane {
                self.pane_focus_future
                    .push((current_window_id, current_tile));
                if self.pane_focus_future.len() > self.focus_history_depth {
                    self.pane_focus_future.remove(0);
                }
            }
            self.windows[idx].navigate_to(tile_id);
            self.active_window = idx;
            // Sync sidebar: router active must match the context of the window we navigated to.
            if let Some(ctx_idx) = self.router.position(|c| c.context_id == ctx_id) {
                self.router.set_active(ctx_idx);
            }
            self.context_active_window.insert(ctx_id, window_id);
            log::info!(
                "focus_history: back — to window={window_id} tile={tile_id:?} ctx={ctx_id} history_len={}",
                self.pane_focus_history.len()
            );
            break;
        }
        self.navigating_history = false;
    }

    /// Step forward through pane focus future (Cmd+]).
    /// Skips stale entries where the window or tile no longer exists.
    pub(crate) fn step_focus_history_forward(&mut self) {
        self.navigating_history = true;
        loop {
            let Some((window_id, tile_id)) = self.pane_focus_future.pop() else {
                log::info!("focus_history: forward exhausted");
                self.navigating_history = false;
                return;
            };
            let window_idx = self.windows.iter().position(|w| w.window_id == window_id);
            let Some(idx) = window_idx else {
                log::info!("focus_history: skipping stale entry window={window_id} tile={tile_id:?} (window gone)");
                continue;
            };
            if self.windows[idx].tree.tiles.get(tile_id).is_none() {
                log::info!("focus_history: skipping stale entry window={window_id} tile={tile_id:?} (tile gone)");
                continue;
            };
            let ctx_id = self.windows[idx].context_id;
            self.remember_outgoing_context_window(ctx_id);

            // Save current focus to history stack before navigating.
            let current_window_id = self.windows[self.active_window].window_id;
            if let Some(current_tile) = self.windows[self.active_window].focused_pane {
                self.pane_focus_history
                    .push((current_window_id, current_tile));
                if self.pane_focus_history.len() > self.focus_history_depth {
                    self.pane_focus_history.remove(0);
                }
            }
            self.windows[idx].navigate_to(tile_id);
            self.active_window = idx;
            // Sync sidebar: router active must match the context of the window we navigated to.
            if let Some(ctx_idx) = self.router.position(|c| c.context_id == ctx_id) {
                self.router.set_active(ctx_idx);
            }
            self.context_active_window.insert(ctx_id, window_id);
            log::info!(
                "focus_history: forward — to window={window_id} tile={tile_id:?} ctx={ctx_id} future_len={}",
                self.pane_focus_future.len()
            );
            break;
        }
        self.navigating_history = false;
    }

    fn remember_outgoing_context_window(&mut self, target_ctx_id: u64) {
        let old_ctx_id = self.windows[self.active_window].context_id;
        if old_ctx_id != target_ctx_id {
            self.context_active_window
                .insert(old_ctx_id, self.windows[self.active_window].window_id);
        }
    }

    /// Re-read configuration from disk and apply what can change without a
    /// restart: theme, font size, shortcuts, confirmations.
    pub(crate) fn reload_config(&mut self) {
        let (fresh, problems) = crate::config::PlexiConfig::read(&crate::config::config_path());
        let errors: Vec<_> = problems.iter().filter(|p| p.is_error()).collect();
        for problem in &errors {
            log::error!("config: reload: {problem}");
        }
        self.last_config_error = (!errors.is_empty()).then(|| {
            let lines: Vec<_> = errors.iter().map(|p| p.to_string()).collect();
            lines.join("\n")
        });
        // A file that cannot be used at all keeps what is running.
        if problems
            .iter()
            .any(|p| p.severity == crate::config::Severity::Unusable)
        {
            return;
        }

        // Log level — applies live; the fern filter reads it atomically per record.
        let new_level = fresh
            .log
            .as_ref()
            .and_then(|l| l.level_filter())
            .unwrap_or(log::LevelFilter::Info);
        if crate::platform::logging::set_level(new_level) {
            log::warn!("log: level changed to {new_level} (config reload)");
        }

        // Theme
        let theme_cfg = crate::ui::theme::resolve_theme_config(&fresh);
        let new_colors = crate::ui::theme::Colors::from_config(&theme_cfg);
        if self.colors != new_colors {
            self.colors = new_colors;
            let dark_mode = new_colors.is_dark();
            crate::ui::theme::setup_style(&self.ctx, &new_colors);
            let window_theme = if dark_mode {
                egui::SystemTheme::Dark
            } else {
                egui::SystemTheme::Light
            };
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::SetTheme(window_theme));
            log::info!("theme: set_window_theme dark_mode={dark_mode} (config reload)");
        }

        // Terminal theme
        let minimum_contrast = fresh.terminal_minimum_contrast();
        if (minimum_contrast - self.theme.minimum_contrast()).abs() > f32::EPSILON {
            log::info!("terminal: minimum_contrast={minimum_contrast} (config reload)");
        }
        self.theme = crate::ui::theme::terminal_theme(&theme_cfg, minimum_contrast);

        // Font size
        if let Some(size) = fresh.font_size {
            if (size - self.default_font_size).abs() > 0.01 {
                self.default_font_size = size;
            }
        }

        self.adopt_config_ui_scale(fresh.ui_scale);

        self.focus_history_depth = fresh.focus_history_depth.unwrap_or(100);

        // Replace the cached config
        self.config = fresh;
        self.key_bindings =
            crate::host::keys::build_key_bindings(self.config.keybindings.as_ref());
        self.binding_table = crate::host::keys::build_binding_table(&self.key_bindings);
        log::info!("keybindings: rebuilt after config reload");

        self.config_notice = None;
        log::info!("config: reloaded");
    }

    /// Show the latest notice for five seconds. A workspace that could not be
    /// restored, or a broken config file, stays up until it is fixed.
    pub(crate) fn draw_config_notice(&self, ctx: &egui::Context) {
        const SHOWN: std::time::Duration = std::time::Duration::from_secs(5);
        let recent = self.config_notice.as_ref().and_then(|(message, at)| {
            let left = SHOWN.saturating_sub(at.elapsed());
            (!left.is_zero()).then(|| (message.clone(), left))
        });
        let message = match recent {
            Some((message, left)) => {
                ctx.request_repaint_after(
                    left + std::time::Duration::from_secs_f32(ctx.input(|i| i.predicted_dt)),
                );
                message
            }
            None => match (&self.workspace_load_failure, &self.last_config_error) {
                (Some(failure), _) => failure.to_string(),
                (None, Some(error)) => format!("Config error: {error}"),
                (None, None) => return,
            },
        };
        crate::ui::toast::ToastShell::bottom("config_notice").show(ctx, &self.colors, |ui| {
            crate::ui::toast::toast_caption(ui, &message, &self.colors);
        });
    }

    pub(crate) fn ask_to_close_pane(&mut self, target: CloseConfirmTarget) {
        log::info!("close_confirm: asking pane={}", target.pane);
        self.pane_close_dialog = Some(target);
    }

    /// Whether the confirm-close layer has a dialog to show.
    pub(crate) fn confirm_close_wanted(&self) -> bool {
        self.pane_close_dialog.is_some() || self.quit_coordinator.asks_user()
    }

    /// A "Close pane?" whose pane was closed another way closes too, and says
    /// so (stint 1500).
    fn dismiss_close_dialog_for_gone_pane(&mut self) {
        let gone = self
            .pane_close_dialog
            .take_if(|target| {
                !self
                    .windows
                    .iter()
                    .any(|window| window.panes.contains_key(&target.pane))
            });
        if let Some(target) = gone {
            self.notice(&format!("{} was already closed", target.label));
        }
    }

    /// The terminals a context close would end.
    pub(crate) fn build_context_close_state(&self, context_id: u64) -> ContextCloseState {
        let mut panes: Vec<_> = self
            .windows
            .iter()
            .filter(|window| window.context_id == context_id)
            .flat_map(|window| window.panes.values())
            .collect();
        panes.sort_by_key(|pane| pane.id);
        ContextCloseState {
            context_id,
            context_name: self.context_name_for(context_id),
            items: panes
                .into_iter()
                .map(|pane| {
                    pane.name
                        .clone()
                        .or_else(|| pane.pty_title.clone())
                        .unwrap_or_else(|| "Terminal".to_string())
                })
                .collect(),
        }
    }

    /// Navigate to a pane by id, updating both `focused_pane` on its window and
    /// `active_window`. Returns `true` if the pane was found.
    pub(crate) fn pane_navigate(&mut self, pane_id: u64) -> bool {
        // Read-only pass: find the window index, tile_id, and context_id before mutating.
        // Using iter() instead of iter_mut() so self.windows borrow ends before we call
        // push_focus_history (which needs &mut self).
        let found_read = self.windows.iter().enumerate().find_map(|(idx, win)| {
            win.tree
                .tiles
                .find_pane(&pane_id)
                .map(|tile_id| (idx, tile_id, win.context_id))
        });
        let Some((idx, tile_id, ctx_id)) = found_read else {
            log::warn!("pane_navigate pane_id={pane_id} not found");
            return false;
        };
        let old_focus = self.windows[self.active_window].focused_pane;
        let old_window_id = self.windows[self.active_window].window_id;
        // Clear any stale zoom on the destination window — a programmatic focus
        // redirect must not leave zoomed_pane pointing at a pane that is no longer focused.
        // Navigating to the zoomed pane itself (a drop or click on it) keeps
        // the zoom (stint 1481).
        if self.windows[idx]
            .zoomed_pane
            .is_some_and(|zoomed| zoomed != tile_id)
        {
            self.windows[idx].clear_zoom();
            log::info!("pane_navigate cleared stale zoom on window={idx}");
        }
        self.remember_outgoing_context_window(ctx_id);
        // navigate_to sets focused_pane and activates the ancestor Tabs container.
        self.windows[idx].navigate_to(tile_id);
        self.push_focus_history(old_window_id, old_focus);
        let prev = self.active_window;
        self.active_window = idx;
        // Sync the router so the sidebar context switcher reflects the
        // new active context immediately (router.active_idx() drives the highlight).
        if let Some(ctx_idx) = self.router.position(|ctx| ctx.context_id == ctx_id) {
            self.router.set_active(ctx_idx);
            self.context_active_window
                .insert(ctx_id, self.windows[idx].window_id);
            log::info!(
                "pane_navigate active_window {prev}→{idx} ctx_idx={ctx_idx} pane_id={pane_id}",
            );
        } else {
            log::warn!(
                "pane_navigate active_window {prev}→{idx} pane_id={pane_id} ctx_id={ctx_id} not found in router"
            );
        }
        self.context_last_pane.insert(ctx_id, pane_id);
        true
    }


    /// Log where focus went, once per change.
    pub(super) fn log_focus_change(&mut self) {
        let window = &self.windows[self.active_window];
        let focus = window.focused_pane.map(|tile| (window.window_id, tile));
        if focus != self.last_logged_focus {
            log::info!("focus: {:?} -> {focus:?}", self.last_logged_focus);
            self.last_logged_focus = focus;
        }
    }

    pub(crate) fn record_context_visit(&mut self, context_id: u64) {
        self.context_visit_history.retain(|&id| id != context_id);
        self.context_visit_history.insert(0, context_id);
        self.context_visit_history.truncate(50);
    }
}

#[cfg(test)]
mod tests {
    




}
