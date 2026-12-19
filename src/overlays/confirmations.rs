use super::*;

impl PlexiApp {
    // layout-gap: no layout-report matrix yet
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
    // layout-gap: no layout-report matrix yet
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

    // layout-gap: no layout-report matrix yet
    pub(crate) fn draw_confirm_close(&mut self, ctx: &egui::Context) {
        let agents_quit = self.quit_coordinator.confirming_agents();
        if let Some(cause) = self.quit_coordinator.save_failure().map(str::to_owned) {
            self.draw_quit_save_failure(ctx, &cause);
            return;
        }
        let actions = [
            crate::ui::dialog::DialogAction::new(
                "close",
                if agents_quit {
                    "Quit Plexi and stop them"
                } else {
                    "Close"
                },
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
        let title = if agents_quit {
            let count = self.working_agent_count();
            if count == 1 {
                "1 agent is working. Quit Plexi and stop them?".to_string()
            } else {
                format!("{count} agents are working. Quit Plexi and stop them?")
            }
        } else {
            match &self.pane_close_dialog {
                Some(target) => format!("Close \u{201c}{}\u{201d}?", target.label),
                None => "Close pane?".to_string(),
            }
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
                    crate::ui::typography::caption(
                        ui,
                        if agents_quit {
                            "Every pane process in this Plexi instance will be stopped."
                        } else {
                            "The running process will be terminated."
                        },
                        &self.colors,
                    );
                });

        let confirmed = response.selected == Some("close");
        let cancelled = response.dismissed || response.selected == Some("cancel");

        if agents_quit && (confirmed || cancelled) {
            self.resolve_quit_confirmation(confirmed);
        } else if confirmed {
            // Taken first: a batch installs the next pane's target, which
            // must survive to name that dialog.
            let asked = self.pane_close_dialog.take();
            if !self.confirm_close_batch_pane() {
                self.confirm_single_close(asked);
            }
        } else if cancelled {
            self.pane_close_dialog = None;
        }
    }

    /// Capability / secret consent modal for the focused view pane.
    /// Called from step 2 of `update()` so it holds exclusive keyboard
    /// ownership before `dispatch_plugin_key_events` runs.
    // layout-gap: no layout-report matrix yet
    pub(crate) fn draw_capability_modal(&mut self, ctx: &egui::Context) {
        let active = self.active_window;
        let pane_id = self.windows[active].focused_pane.and_then(|tile| {
            crate::app::PlexiApp::find_pane_in_tile(&self.windows[active].tree, tile)
        });
        if let Some(pane_id) = pane_id {
            if let Some(app) = self.windows[active]
                .panes
                .get_mut(&pane_id)
                .and_then(|pane| pane.as_view_mut())
            {
                match &mut app.runtime {
                    crate::host::pane::ViewRuntime::Wasm(runtime) => {
                        runtime.draw_capability_modal(ctx, &self.colors, self.synthetic_input_frame)
                    }
                    crate::host::pane::ViewRuntime::Python(runtime) => {
                        runtime.draw_capability_modal(ctx, &self.colors, self.synthetic_input_frame)
                    }
                    crate::host::pane::ViewRuntime::Builtin(_) => {}
                }
            }
        }
    }

    /// Context-close confirmation dialog. Shows pane inventory with three choices:
    /// Close All (Enter), Dissolve (D), Cancel (Escape).
    // layout-gap: no layout-report matrix yet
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
        // Dissolve only exists for a context reached through a Portal tile.
        // Offering it on a top-level context reads as a broken command: the
        // key is consumed and `dissolve_portal` early-returns.
        if state.can_dissolve {
            actions.push(
                crate::ui::dialog::DialogAction::new(
                    "dissolve",
                    "Dissolve",
                    crate::ui::button::ButtonKind::Secondary,
                )
                .destructive()
                .shortcut(crate::ui::dialog::DialogShortcut::new(
                    &["D"],
                    egui::Modifiers::NONE,
                    egui::Key::D,
                )),
            );
        }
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
                        let label = format!("{} — {}", item.kind, item.name);
                        crate::ui::typography::caption(ui, label, &colors);
                    }
                });

        let close_all = response.selected == Some("close_all");
        let dissolve = response.selected == Some("dissolve");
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
        } else if dissolve {
            log::info!(
                "context_close: dissolve ctx={} name={:?}",
                state.context_id,
                state.context_name
            );
            self.dissolve_portal(state.context_id);
            self.mark_workspace_dirty();
        } else if cancelled {
            log::info!("context_close: cancelled ctx={}", state.context_id);
        } else {
            // No input yet — put state back for the next frame.
            self.pending_context_close = Some(state);
        }
    }

    /// Primary notification surface: a keyboard-first centered modal over the
    /// work area. Renders the front of the queue.
    ///
    /// Enter / option-select / input-submit dispatches exactly one
    /// `DeliverNotifyAction` and removes the notification from the queue.
    /// Esc defers: the modal closes but the notification stays in the
    /// queue (reopen with Cmd+Shift+A to come back to it). No
    /// NotifyAction is dispatched on Esc — the plugin hasn't been answered.
    /// Required notifications reject Esc.
    ///
    /// Input map (all kinds):
    ///   Esc        — defer (only when `required == false`); keeps in queue
    ///
    /// `kind = message`:
    ///   Enter | Space — Acknowledge
    ///
    /// `kind = choice`:
    ///   ↑/↓ or j/k   — move focus
    ///   Enter | Space — confirm focused option
    ///   1-9          — direct-select the Nth option
    ///   per-option `shortcut` — direct-select that option
    ///
    /// `kind = input`:
    ///   text typing  — edits buffer
    ///   Enter        — submit (only if non-empty OR `required == false`)
    pub(crate) fn confirm_close_handle_key(
        &mut self,
        _input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        crate::app::view_trait::KeyDisposition::Consumed
    }

    pub(crate) fn context_close_confirm_handle_key(
        &mut self,
        _input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        crate::app::view_trait::KeyDisposition::Consumed
    }

    pub(crate) fn capability_modal_handle_key(
        &mut self,
        _input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        crate::app::view_trait::KeyDisposition::Consumed
    }

    // layout-gap: no layout-report matrix yet
    pub(crate) fn draw_raw_wasm_review_modal(&mut self, ctx: &egui::Context) {
        let request = self
            .focus_stack
            .opening(crate::app::FocusKind::RawWasmReview)
            .and_then(|opening| opening.request.as_deref())
            .and_then(|id| id.parse::<u64>().ok());
        let Some((index, review)) = self
            .pending_raw_wasm_launches
            .iter()
            .enumerate()
            .find(|(_, review)| Some(review.request_id) == request)
            .map(|(index, review)| (index, review.clone()))
        else {
            return;
        };
        let now = std::time::Instant::now();
        self.raw_wasm_review_guard
            .present(review.request_id, ctx.cumulative_pass_nr(), now);
        let input = self
            .raw_wasm_review_guard
            .input(now, self.synthetic_input_frame);
        if !input.armed {
            ctx.request_repaint_after(self.raw_wasm_review_guard.remaining(now));
        }
        let colors = self.colors;
        let actions = raw_wasm_review_actions();
        let response =
            raw_wasm_review_modal(&actions)
                .consent_input(input)
                .show(ctx, &colors, |ui| {
                    crate::ui::typography::caption(
                        ui,
                        format!("{} requests host imports:", review.plugin_id),
                        &colors,
                    );
                    for capability in &review.missing_capabilities {
                        crate::ui::typography::caption(ui, format!("- {capability}"), &colors);
                    }
                    crate::ui::typography::caption(
                        ui,
                        format!("Path: {}", review.wasm_path.display()),
                        &colors,
                    );
                });

        if response.selected == Some("allow") {
            let evidence = match self.raw_wasm_review_guard.witness(crate::broker::consent::ConsentDecision {
                displayed: review.request_id,
                target: &review.plugin_id,
                choice: "allow",
                refuses: false,
                now,
                synthetic: self.synthetic_input_frame,
            }) {
                Ok(evidence) => evidence,
                Err(error) => {
                    log::info!("raw_wasm_review: allow not applied: {error}");
                    return;
                }
            };
            let Some(review) = self.pending_raw_wasm_launches.remove(index) else {
                return;
            };
            let Ok(decision) = evidence.admit(&review.plugin_id, "allow") else {
                log::info!(
                    "raw_wasm_review: allow not applied: evidence is not for {}",
                    review.plugin_id
                );
                return;
            };
            // The choice goes to the same start operation as every launch:
            // it re-resolves the owner and checks current admission before
            // recording any import grant (stint 1398).
            log::info!(
                "raw_wasm_review: allowed {} imports for plugin_id={} path={}",
                review.missing_capabilities.len(),
                review.plugin_id,
                review.wasm_path.display()
            );
            if let Err(err) = self.open_wasm_view_pane(
                &review.plugin_id,
                &review.wasm_path,
                review.workspace_root,
                review.launch_args,
                Some((&review.missing_capabilities, &review.package, decision)),
            ) {
                log::warn!(
                    "raw_wasm_review: approved launch failed for plugin_id={} path={}: {err}",
                    review.plugin_id,
                    review.wasm_path.display()
                );
            }
        } else if response.dismissed || response.selected == Some("deny") {
            if let Some(review) = self.pending_raw_wasm_launches.remove(index) {
                log::info!(
                    "raw_wasm_review: denied plugin_id={} path={}",
                    review.plugin_id,
                    review.wasm_path.display()
                );
            }
        }
        self.sync_raw_wasm_review_focus();
    }

    pub(crate) fn raw_wasm_review_handle_key(
        &mut self,
        _input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        crate::app::view_trait::KeyDisposition::Consumed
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


/// The actions of this dialog, shared with its keyboard test (stint 1493).
pub(crate) fn raw_wasm_review_actions() -> [crate::ui::dialog::DialogAction<'static>; 2] {
    [
        crate::ui::dialog::DialogAction::new(
            "allow",
            "Allow and remember",
            crate::ui::button::ButtonKind::Primary,
        )
        .shortcut(crate::ui::dialog::DialogShortcut::new(
            &["Enter"],
            egui::Modifiers::NONE,
            egui::Key::Enter,
        )),
        crate::ui::dialog::DialogAction::new("deny", "Deny", crate::ui::button::ButtonKind::Danger)
            .refuses()
            .shortcut(crate::ui::dialog::DialogShortcut::new(
                &["Esc"],
                egui::Modifiers::NONE,
                egui::Key::Escape,
            )),
    ]
}

/// Consent and quit-without-saving dialogs do not trap Tab or route Enter to a
/// focused action (stint 1493 critic): an approving or destructive action
/// must never be one stray Tab and Enter away. Keyboard reach for consent is
/// stint 1498's guard.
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

pub(crate) fn raw_wasm_review_modal<'a>(
    actions: &'a [crate::ui::dialog::DialogAction<'a>],
) -> crate::ui::dialog::ActionModal<'a> {
    crate::ui::dialog::ActionModal::new(
        "raw_wasm_review_overlay",
        "Raw WASM import review",
        actions,
    )
    .focus_surface(crate::ui::focus::SurfaceKey::Overlay(
        crate::app::input_owner::OverlaySurface::Layer(
            crate::app::FocusKind::RawWasmReview,
        ),
    ))
    .width(super::MODAL_WIDTH)
}

#[cfg(test)]
mod keyboard_reach_tests {
    #[test]
    fn review_dialog_registers_its_focus_boundary() {
        let quit = super::quit_save_failure_actions();
        assert!(!super::quit_save_failure_modal(&quit).traps_focus());
        let review = super::raw_wasm_review_actions();
        assert!(super::raw_wasm_review_modal(&review).traps_focus());
        let capability = crate::host::wasm_pane::capability_prompt_actions();
        assert!(!crate::host::wasm_pane::capability_prompt_modal(&capability).traps_focus());
    }
}
