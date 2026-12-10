//! Opening, closing and applying picker commands; the invocation a row acts for.

use super::*;

impl PlexiApp {
    pub(super) fn palette_shortcut(&self, command: &PaletteCommand) -> Option<String> {
        self.key_bindings
            .chord_for_action(command)
            .map(shortcut_label)
    }

    pub(super) fn registered_command_unavailable(
        &self,
        command: &PaletteCommand,
    ) -> Option<std::borrow::Cow<'static, str>> {
        self.command_unavailability(
            command,
            self.palette_config_workspace_root.as_deref(),
            self.host
                .pane_selection(self.windows[self.active_window].window_id),
        )
    }

    pub(crate) fn command_unavailability(
        &self,
        command: &PaletteCommand,
        config_workspace: Option<&std::path::Path>,
        selection: Option<&plexi_host_model::model::PaneSelection>,
    ) -> Option<std::borrow::Cow<'static, str>> {
        let reason = match command.palette_entry().map(|entry| entry.requirement) {
            Some(CommandRequirement::Workspace) if config_workspace.is_none() => {
                "Open a workspace first"
            }
            Some(CommandRequirement::Selection)
                if selection.is_none_or(|selection| selection.panes.len() < 2) =>
            {
                "Select at least two panes"
            }
            Some(CommandRequirement::Update) if self.update_status.ready().is_none() => {
                "No update is ready to install"
            }
            Some(CommandRequirement::Assistant) if self.config.core_only.unwrap_or(false) => {
                "Assistant is unavailable in core-only mode"
            }
            _ => return command_experiment_off(command).map(Into::into),
        };
        Some(reason.into())
    }

    pub(super) fn command_focus(&self) -> PaletteFocusTarget {
        let window = &self.windows[self.active_window];
        PaletteFocusTarget {
            context_id: window.context_id,
            window_id: window.window_id,
            pane_id: self.focused_pane_id(),
        }
    }

    fn command_invocation(
        &self,
        commands_workspace: Option<std::path::PathBuf>,
        config_workspace: Option<std::path::PathBuf>,
    ) -> PaletteInvocation {
        let focus = self.command_focus();
        PaletteInvocation {
            focus,
            selection: self.host.pane_selection(focus.window_id).cloned(),
            context_root: self.router.active().root.clone(),
            commands_workspace,
            config_workspace,
        }
    }

    pub(crate) fn palette_invocation(&self) -> PaletteInvocation {
        self.command_invocation(
            self.palette_workspace_root.clone(),
            self.palette_config_workspace_root.clone(),
        )
    }

    pub(crate) fn keyboard_command_invocation(&self, action: &PaletteCommand) -> PaletteInvocation {
        let opening_palette =
            *action == PaletteCommand::ToggleCommandPalette && !self.command_palette_open();
        let commands_workspace = if opening_palette
            || matches!(
                action,
                PaletteCommand::OpenConfig
                    | PaletteCommand::OpenWorkspaceCommands
                    | PaletteCommand::UiUpcycle(_)
            ) {
            self.commands_workspace_root_at_focus()
        } else {
            None
        };
        let config_workspace = if opening_palette
            || matches!(
                action,
                PaletteCommand::OpenConfig
                    | PaletteCommand::OpenWorkspaceConfig
                    | PaletteCommand::OpenWorkspaceCommands
            ) {
            self.active_config_workspace_root()
        } else {
            None
        };
        self.command_invocation(commands_workspace, config_workspace)
    }

    pub(crate) fn input_origin(&self) -> InputOrigin {
        if self.synthetic_input_frame {
            InputOrigin::Synthetic(self.synthetic_input_pane)
        } else {
            InputOrigin::Human
        }
    }

    pub(crate) fn capture_command_activation(
        &self,
        origin: InputOrigin,
        capture_root: bool,
    ) -> ActivationInput<crate::host::context::PaneCwd> {
        let window = &self.windows[self.active_window];
        ActivationInput {
            origin,
            pane_root: if capture_root {
                window.focused_root_source(window.context_id)
            } else {
                None
            },
            args: Vec::new(),
        }
    }

    pub(super) fn capture_palette_activation(
        &self,
        origin: InputOrigin,
    ) -> ActivationInput<crate::host::context::PaneCwd> {
        self.capture_command_activation(
            origin,
            self.host
                .picker(PickerId::Palette)
                .is_some_and(|picker| picker.active_stop().source == COMMANDS_SOURCE),
        )
    }

    pub(crate) fn command_palette_open(&self) -> bool {
        self.host
            .picker(PickerId::Palette)
            .is_some_and(|picker| picker.is_open())
    }

    /// Open the palette on its first stop with `query` typed. Callers resolve
    /// the open-time caches (`palette_workspace_root`, notes, user commands)
    /// first.
    pub(crate) fn open_command_palette(&mut self, query: &str) {
        self.palette_sources.view_commands = None;
        self.palette_sources.invocation = Some(self.palette_invocation());
        self.palette_sources.opener = PaletteOpener::Palette;
        // Usage history loads in the background on the first open.
        self.palette_sources
            .usage
            .start(crate::host::picker_sources::usage::usage_path());
        self.palette_input.reset(query);
        self.begin_palette_agents_session();
        self.apply_palette_command(PickerCommand::Open {
            stop: PALETTE_STOPS[0].id,
            query: query.to_owned(),
        });
        self.palette_input.opening = self
            .focus_stack
            .opening(crate::app::FocusKind::CommandPalette)
            .map(|opening| opening.id);
    }

    /// Open the palette straight into `command`'s fields on `invocation`,
    /// the target its caller captured; the palette captures none of its own.
    /// The route a menu entry or key chord with fields takes, so they and
    /// Cmd+P share one form (stints 1394, 1958). Esc closes it.
    pub(crate) fn open_command_palette_form(
        &mut self,
        command: DiscoveredCommand,
        invocation: PaletteInvocation,
        opener: PaletteOpener,
    ) {
        let id = CommandRowId::Command(command.action.clone());
        let shortcut = id
            .registered_command()
            .and_then(|command| self.palette_shortcut(command));
        let (row, _) = PaletteEntry::Command(command, vec!["cmd"]).into_row("", shortcut);
        let key = row.key.clone();
        self.palette_sources.view_commands = None;
        self.palette_sources.form_request = None;
        self.palette_sources.invocation = Some(invocation);
        self.palette_sources.opener = opener;
        self.palette_input.reset("");
        self.apply_palette_command(PickerCommand::OpenForm {
            stop: PALETTE_STOPS[0].id,
            row: Box::new(row),
        });
        let Some(generation) = self
            .host
            .picker(PickerId::Palette)
            .filter(|picker| picker.form().is_some())
            .map(|picker| picker.generation())
        else {
            log::warn!("palette: the form for {} did not open", key.as_str());
            self.palette_sources.invocation = None;
            return;
        };
        log::info!("palette: opened the form of {}", key.as_str());
        self.palette_answer = Some(PaletteAnswer {
            generation,
            pips: Default::default(),
            targets: std::collections::HashMap::from([(key, PaletteTarget::Command(id))]),
            agent_targets: Default::default(),
        });
        self.sync_command_palette_focus();
        self.palette_input.opening = self
            .focus_stack
            .opening(crate::app::FocusKind::CommandPalette)
            .map(|opening| opening.id);
        self.ctx.request_repaint();
    }

    /// Answer the open form's check or Tab completion from its row's
    /// target: a view command asks its view; any other row has nothing to
    /// check or complete.
    pub(super) fn service_palette_form(&mut self) {
        let Some(request) = self.palette_sources.form_request.take() else {
            return;
        };
        let target = |app: &Self, row: &RowKey, generation: u64| {
            app.palette_answer
                .as_ref()
                .filter(|answer| answer.generation == generation)
                .and_then(|answer| answer.targets.get(row))
                .cloned()
        };
        match request {
            FormRequest::Check {
                row,
                generation,
                values,
            } => {
                let result = match target(self, &row, generation) {
                    Some(PaletteTarget::Command(CommandRowId::Command(
                        PaletteCommand::RunViewCommand(command),
                    ))) => self.check_view_command(&command, &values),
                    Some(_) => Ok(()),
                    None => Err(
                        "This command is no longer listed. Reopen the command palette to try again."
                            .to_owned(),
                    ),
                };
                if let Err(reason) = &result {
                    log::info!("palette: form refused row={} reason={reason}", row.as_str());
                }
                self.apply_palette_command(PickerCommand::FormChecked(result));
            }
            FormRequest::Complete {
                row,
                generation,
                field,
                values,
            } => {
                let Some(PaletteTarget::Command(CommandRowId::Command(
                    PaletteCommand::RunViewCommand(command),
                ))) = target(self, &row, generation)
                else {
                    return;
                };
                let Some(to) = self.complete_view_command_field(&command, field, &values) else {
                    log::info!(
                        "palette: nothing completes field {field} of {}",
                        row.as_str()
                    );
                    return;
                };
                log::info!("palette: completed field {field} of {}", row.as_str());
                self.apply_palette_command(PickerCommand::FieldCompleted {
                    field,
                    from: values[field].clone(),
                    to,
                });
                if let Some(picker) = self.host.picker(PickerId::Palette) {
                    self.palette_input.draft = picker.field_text().to_owned();
                    self.palette_input.caret_to_end = true;
                }
            }
        }
    }

    pub(crate) fn close_command_palette(&mut self) {
        self.apply_palette_command(PickerCommand::Close);
    }

    /// Run one picker command through the model and service its effects in
    /// order. `Query` is answered from `App::logic` (`refresh_command_palette`),
    /// so no source I/O runs on the draw path. `Activate` comes before
    /// `Closed`; the row runs after the close, with focus synchronized once.
    pub(crate) fn apply_palette_command(
        &mut self,
        command: PickerCommand<crate::host::context::PaneCwd>,
    ) {
        let field_owner = self
            .host
            .picker(PickerId::Palette)
            .map(|picker| picker.field_owner());
        let effects = self
            .host
            .apply(HostAction::Picker(PickerId::Palette, command));
        if let Some(picker) = self.host.picker(PickerId::Palette) {
            // The one text field now edits something else: show its text.
            if picker.is_open() && Some(picker.field_owner()) != field_owner {
                self.palette_input.draft = picker.field_text().to_owned();
            }
        }
        if effects.is_empty() {
            return;
        }
        let mut invocation = None;
        let mut opener = PaletteOpener::Palette;
        let mut activation = None;
        for HostEffect::Picker(id, effect) in effects {
            match effect {
                PickerEffect::Query {
                    source,
                    text,
                    generation,
                } => log::debug!(
                    "palette: {id:?} query generation {generation} ({} chars) waits for source '{source}' in logic",
                    text.chars().count()
                ),
                PickerEffect::Activate { stamp, row, action, input } => {
                    // Own the target before Closed releases its answer and session.
                    let answer = self
                        .palette_answer
                        .as_ref()
                        .filter(|answer| answer.generation == stamp.generation);
                    if row.source() == AGENTS_SOURCE {
                        if let Some(target) = answer
                            .and_then(|answer| answer.agent_targets.get(&row))
                            .cloned()
                        {
                            #[cfg(test)]
                            palette_test_log::activated(row.clone());
                            self.palette_sources.usage.record(row.as_str());
                            self.queue_palette_agent_activation(target, action, input.origin);
                        } else {
                            log::warn!("palette: no target for an activated agent row");
                        }
                        continue;
                    }
                    match answer.and_then(|answer| answer.targets.get(&row)).cloned() {
                        Some(PaletteTarget::Command(id)) if id.action().id == action => {
                            self.palette_sources.usage.record(row.as_str());
                            activation = Some((PaletteTarget::Command(id), input));
                        }
                        Some(PaletteTarget::Command(id)) if ASSIGN_SHORTCUT.id == action => {
                            activation = id.assignable_command().cloned()
                                .map(|command| (PaletteTarget::AssignShortcut(command), input));
                        }
                        Some(PaletteTarget::File(path)) if OPEN_FILE.id == action => {
                            self.palette_sources.usage.record(row.as_str());
                            activation = Some((PaletteTarget::File(path), input));
                        }
                        Some(PaletteTarget::File(_)) if RESET_RANKING.id == action => {
                            self.palette_sources.usage.reset(row.as_str());
                        }
                        Some(_) => log::warn!("palette: row has no action '{action}'"),
                        None => log::warn!("palette: no target for an activated row"),
                    }
                }
                PickerEffect::LoadPreview { row, kind } => self.load_palette_preview(row, kind),
                PickerEffect::CheckForm {
                    stamp, row, values, ..
                } => {
                    self.palette_sources.form_request = Some(FormRequest::Check {
                        row,
                        generation: stamp.generation,
                        values,
                    });
                    self.ctx.request_repaint();
                }
                PickerEffect::CompleteField {
                    stamp,
                    row,
                    field,
                    values,
                    ..
                } => {
                    self.palette_sources.form_request = Some(FormRequest::Complete {
                        row,
                        generation: stamp.generation,
                        field,
                        values,
                    });
                    self.ctx.request_repaint();
                }
                PickerEffect::Unavailable { reason } => {
                    log::info!("palette: {id:?} notice for unavailable row: {reason}");
                    self.attention_queue.transient_hint =
                        Some((reason.into_owned(), std::time::Instant::now()));
                    self.ctx.request_repaint();
                }
                PickerEffect::Closed => {
                    self.palette_input.reset("");
                    self.palette_answer = None;
                    let sources = &mut self.palette_sources;
                    sources.view_commands = None;
                    sources.form_request = None;
                    sources.root = None;
                    invocation = sources.invocation.take();
                    opener = std::mem::take(&mut sources.opener);
                    sources.asked = None;
                    sources.texture = None;
                    self.palette_agents = Default::default();
                }
            }
        }
        self.sync_command_palette_focus();
        if let Some((target, input)) = activation {
            self.run_palette_target(target, invocation.as_ref(), opener, input);
        }
    }

    /// Open the files the palette activated: resolve each against host state
    /// here, read it on a worker, and finish the open once the read is in.
    pub(super) fn drain_palette_opens(&mut self) {
        for (path, invocation) in std::mem::take(&mut self.palette_sources.queued_opens) {
            let Some(request) =
                self.open_request(invocation.focus.pane_id.unwrap_or_default(), &path)
            else {
                continue;
            };
            let (done, prepared) = std::sync::mpsc::channel();
            let wake = std::sync::Arc::clone(&self.ui_wake);
            let spawned = std::thread::Builder::new()
                .name("plexi-palette-open".to_owned())
                .spawn(move || {
                    // The receiver is gone only when the host shut down.
                    let _closed = done.send(crate::app::file_open::prepare_open(request));
                    wake.wake("palette_open");
                });
            match spawned {
                Ok(_) => self.palette_sources.preparing.push((invocation, prepared)),
                Err(error) => log::warn!("palette: could not start opening a file: {error}"),
            }
        }
        for (invocation, prepared) in std::mem::take(&mut self.palette_sources.preparing) {
            match prepared.try_recv() {
                Ok(prepared) => {
                    self.finish_open(invocation.focus.pane_id.unwrap_or_default(), prepared);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.palette_sources.preparing.push((invocation, prepared));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    log::warn!("palette: a file open's reader exited without an answer");
                }
            }
        }
    }
}
