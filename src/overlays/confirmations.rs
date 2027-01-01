use super::*;

impl PlexiApp {
    pub(crate) fn draw_quit_confirm_overlay(&self, ctx: &egui::Context) {
        let count = self.quit_coordinator.keyboard_presses();
        let shortcut = crate::ui::shortcuts::egui_chord_label(self.key_bindings.quit);
        crate::ui::toast::ToastShell::bottom("quit_confirm_overlay").show(
            ctx,
            &self.colors,
            |ui| {
                // layout-raw: src/ui/toast.rs: The quit toast uses a content-sized row for its caption and progress dots; the registered toast fixture renders the quit state.
                ui.horizontal(|ui| {
                    let dots = crate::ui::toast::ProgressDots::new(count, 3);
                    ui.scope(|ui| {
                        ui.set_max_width(
                            (ui.available_width() - dots.width() - ui.spacing().item_spacing.x)
                                .max(0.0),
                        );
                        crate::ui::toast::toast_caption(
                            ui,
                            format!("{shortcut} pressed {count} of 3 — press again to quit"),
                            &self.colors,
                        );
                    });
                    dots.show(ui, &self.colors);
                });
            },
        );
    }

    /// Shown when the final quit save failed `MAX_QUIT_SAVE_ATTEMPTS` times.
    fn draw_quit_save_failure(&mut self, ctx: &egui::Context, cause: &str) {
        let actions = quit_save_failure_actions();
        let response = quit_save_failure_modal(&actions)
            .destructive_input(self.synthetic_input_frame)
            .show(ctx, &self.colors, |ui| {
                crate::ui::typography::caption(ui, cause, &self.colors);
                crate::ui::typography::caption(
                    ui,
                    "Quitting now leaves the saved workspace file as it is.",
                    &self.colors,
                );
            });
        if response.selected == Some("quit_without_saving") {
            self.resolve_quit_save_failure(true);
        } else if response.dismissed || response.selected == Some("cancel") {
            self.resolve_quit_save_failure(false);
        }
    }

    pub(crate) fn draw_confirm_close(&mut self, ctx: &egui::Context) {
        if let Some(cause) = self.quit_coordinator.save_failure().map(str::to_owned) {
            self.draw_quit_save_failure(ctx, &cause);
            return;
        }
        let quitting = self.quit_coordinator.confirming_running();
        let actions = [
            crate::ui::dialog::DialogAction::new(
                "close",
                if quitting { "Quit" } else { "Close" },
                crate::ui::button::ButtonKind::Danger,
            )
            .destructive()
            .shortcut(crate::ui::dialog::DialogShortcut::new(
                &["Enter"],
                egui::Modifiers::NONE,
                egui::Key::Enter,
            )),
            crate::ui::dialog::DialogAction::new(
                "cancel",
                "Cancel",
                crate::ui::button::ButtonKind::Secondary,
            )
            .refuses()
            .shortcut(crate::ui::dialog::DialogShortcut::new(
                &["Esc"],
                egui::Modifiers::NONE,
                egui::Key::Escape,
            )),
        ];
        let target = self.pane_close_dialog.clone();
        let (title, message) = match &target {
            _ if quitting => ("Quit Plexi?".to_string(), self.running_commands_summary()),
            Some(target) => (
                format!("Close \u{201c}{}\u{201d}?", target.label),
                "The running process will be terminated.".to_string(),
            ),
            None => return,
        };
        let response =
            crate::ui::dialog::ActionModal::new("confirm_close_overlay", &title, &actions)
                .focus_surface(crate::ui::focus::SurfaceKey::Overlay(
                    crate::app::input_owner::OverlaySurface::Layer(
                        crate::app::FocusKind::ConfirmClose,
                    ),
                ))
                .destructive_input(self.synthetic_input_frame)
                .width(super::MODAL_WIDTH)
                .show(ctx, &self.colors, |ui| {
                    crate::ui::typography::caption(ui, &message, &self.colors);
                });

        let confirmed = response.selected == Some("close");
        let cancelled = response.dismissed || response.selected == Some("cancel");
        if !confirmed && !cancelled {
            return;
        }
        if quitting {
            self.resolve_quit_confirmation(confirmed);
            return;
        }
        self.pane_close_dialog = None;
        if confirmed {
            self.confirm_single_close(target);
        }
    }

    /// Context-close confirmation dialog: every terminal it would end, then
    /// Close all (Enter) or Cancel (Escape).
    pub(crate) fn draw_context_close_confirm(&mut self, ctx: &egui::Context) {
        let state = match self.pending_context_close.take() {
            Some(s) => s,
            None => return,
        };

        let colors = self.colors;
        let title = if state.context_name.is_empty() {
            "Close context?".to_string()
        } else {
            format!("Close \"{}\"?", state.context_name)
        };
        let mut actions = vec![crate::ui::dialog::DialogAction::new(
            "close_all",
            "Close all",
            crate::ui::button::ButtonKind::Danger,
        )
        .destructive()
        .shortcut(crate::ui::dialog::DialogShortcut::new(
            &["Enter"],
            egui::Modifiers::NONE,
            egui::Key::Enter,
        ))];
        actions.push(
            crate::ui::dialog::DialogAction::new(
                "cancel",
                "Cancel",
                crate::ui::button::ButtonKind::Secondary,
            )
            .refuses()
            .shortcut(crate::ui::dialog::DialogShortcut::new(
                &["Esc"],
                egui::Modifiers::NONE,
                egui::Key::Escape,
            )),
        );
        let response =
            crate::ui::dialog::ActionModal::new("ctx_close_confirm_modal", &title, &actions)
                .focus_surface(crate::ui::focus::SurfaceKey::Overlay(
                    crate::app::input_owner::OverlaySurface::Layer(
                        crate::app::FocusKind::ContextCloseConfirm,
                    ),
                ))
                .destructive_input(self.synthetic_input_frame)
                .width(super::MODAL_WIDTH)
                .show(ctx, &colors, |ui| {
                    for item in &state.items {
                        crate::ui::typography::caption(ui, item, &colors);
                    }
                });

        let close_all = response.selected == Some("close_all");
        let cancelled = response.dismissed || response.selected == Some("cancel");

        if close_all {
            let idx = self
                .router
                .iter()
                .position(|c| c.context_id == state.context_id);
            if let Some(i) = idx {
                log::info!(
                    "context_close: close_all ctx={} name={:?}",
                    state.context_id,
                    state.context_name
                );
                self.delete_context(i);
                self.mark_workspace_dirty();
            } else {
                log::warn!(
                    "context_close: close_all ctx={} not found in router",
                    state.context_id
                );
            }
        } else if cancelled {
            log::info!("context_close: cancelled ctx={}", state.context_id);
        } else {
            // No input yet — put state back for the next frame.
            self.pending_context_close = Some(state);
        }
    }

}

/// The actions of this dialog, shared with its keyboard test (stint 1493).
/// The safe action first and as the Enter default; the data-losing one last,
/// on its own key (stint 1505).
pub(crate) fn quit_save_failure_actions() -> [crate::ui::dialog::DialogAction<'static>; 2] {
    [
        crate::ui::dialog::DialogAction::new(
            "cancel",
            "Cancel",
            crate::ui::button::ButtonKind::Secondary,
        )
        .shortcut(crate::ui::dialog::DialogShortcut::new(
            &["Esc"],
            egui::Modifiers::NONE,
            egui::Key::Escape,
        )),
        crate::ui::dialog::DialogAction::new(
            "quit_without_saving",
            "Quit without saving",
            crate::ui::button::ButtonKind::Danger,
        )
        .destructive()
        .shortcut(crate::ui::dialog::DialogShortcut::new(
            &["Q"],
            egui::Modifiers::NONE,
            egui::Key::Q,
        )),
    ]
}


/// The quit-without-saving dialog keeps its destructive action off the Tab path.
pub(crate) fn quit_save_failure_modal<'a>(
    actions: &'a [crate::ui::dialog::DialogAction<'a>],
) -> crate::ui::dialog::ActionModal<'a> {
    crate::ui::dialog::ActionModal::new(
        "confirm_close_overlay",
        "Workspace could not be saved",
        actions,
    )
    .default_action("cancel")
    .width(super::MODAL_WIDTH)
}
