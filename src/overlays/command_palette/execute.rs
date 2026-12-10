//! Running the selected row.

use super::*;

impl PlexiApp {
    /// Run an activated row: a Commands row, or open a file through the
    /// host's one open resolver, anchored on the pane the palette serves.
    pub(super) fn run_palette_target(
        &mut self,
        target: PaletteTarget,
        invocation: Option<&PaletteInvocation>,
        opener: PaletteOpener,
        input: ActivationInput<crate::host::context::PaneCwd>,
    ) {
        if let (PaletteOpener::Chord(bound), PaletteTarget::Command(_)) = (opener, &target) {
            self.submit_chord_form(*bound, input);
            return;
        }
        match target {
            PaletteTarget::Command(id) => {
                // A view command whose view is gone refuses by its own name
                // before the invocation check would refuse generically.
                if let CommandRowId::Command(PaletteCommand::RunViewCommand(target)) = &id {
                    if !self.view_command_target_live(target) {
                        self.run_view_command(target.clone(), input.origin, input.args);
                        return;
                    }
                }
                if id.registered_command().is_some_and(|command| {
                    invocation.is_none_or(|invocation| {
                        !self.revalidate_palette_invocation(command, invocation)
                    })
                }) {
                    return;
                }
                self.run_palette_selection_with_input(id, invocation, input);
            }
            PaletteTarget::AssignShortcut(command) => {
                // Validated here, on the activating pass, then only queued,
                // so a focus change before `App::logic` drains it cannot
                // drop the edit (stint 1802).
                let Some(invocation) = invocation else {
                    return;
                };
                if self.revalidate_palette_invocation(&command, invocation) {
                    log::info!("palette: queued binding edit id={}", command.command_id());
                    self.palette_sources.queued_binding_edit = Some(command);
                    self.ctx.request_repaint();
                }
            }
            PaletteTarget::File(path) => {
                #[cfg(test)]
                if let Some(key) = crate::host::picker_sources::files::file_key(&path) {
                    palette_test_log::activated(key);
                }
                // Validated here, on the activating pass, then only queued:
                // the open reads the disk, so it is resolved in `App::logic`
                // and read on a worker, and keeps its anchor pane even if
                // focus moves before then (stint 1392).
                let Some(invocation) = invocation else {
                    return;
                };
                if self.check_palette_invocation("file.open", "Open File", invocation) {
                    log::info!(
                        "palette: queued file.open pane={:?}",
                        invocation.focus.pane_id
                    );
                    self.palette_sources
                        .queued_opens
                        .push((path, invocation.clone()));
                    self.ctx.request_repaint();
                }
            }
        }
    }

    fn revalidate_palette_invocation(
        &mut self,
        command: &PaletteCommand,
        invocation: &PaletteInvocation,
    ) -> bool {
        self.check_palette_invocation(&command.command_id(), &command.display_name(), invocation)
    }

    /// True when the pane, window, context and selection the palette was
    /// opened on are still current. Otherwise refuses `name` visibly, as a
    /// closed target refuses.
    fn check_palette_invocation(
        &mut self,
        id: &str,
        name: &str,
        invocation: &PaletteInvocation,
    ) -> bool {
        if self.palette_invocation_current(invocation) {
            return true;
        }
        let PaletteFocusTarget {
            context_id,
            window_id,
            pane_id,
        } = invocation.focus;
        let id = crate::host::guest_text::shown(id);
        log::info!("command: rejected id={id} context={context_id} window={window_id} pane={pane_id:?} reason=invoking target changed");
        self.attention_queue.transient_hint = Some((
            format!(
                "{name} is unavailable: the pane, window, context or selection changed. Reopen the command palette to try again."
            ),
            std::time::Instant::now(),
        ));
        false
    }

    /// True when the pane, window, context and selection `invocation`
    /// captured are still the ones in focus.
    fn palette_invocation_current(&self, invocation: &PaletteInvocation) -> bool {
        invocation.focus == self.command_focus()
            && invocation.selection.as_ref() == self.host.pane_selection(invocation.focus.window_id)
            && invocation.context_root == self.router.active().root
    }

    /// Run a chord-opened form's command with the submitted field values.
    /// The command acts for the pane, window and context the chord captured,
    /// wherever focus is now; it refuses only when that pane closed or its
    /// window or context changed. It acts under the restrictions of both the
    /// input that pressed the chord and the input that submitted, so a form
    /// injected input opened never runs with a person's authority.
    fn submit_chord_form(
        &mut self,
        mut command: PendingUserCommand,
        input: ActivationInput<crate::host::context::PaneCwd>,
    ) {
        let PaletteFocusTarget {
            context_id,
            window_id,
            pane_id,
        } = command.invocation.focus;
        let pane_closed =
            pane_id.is_some_and(|pane| !self.windows.iter().any(|w| w.panes.contains_key(&pane)));
        let target_live = self.user_command_window(&command).is_some()
            && self.context_root_for(context_id).as_ref() == Some(&command.invocation.context_root);
        if !target_live {
            let reason = if pane_closed {
                "the pane its key chord was pressed in has closed"
            } else {
                "the pane, window or context its key chord was pressed in changed"
            };
            log::info!(
                "command: rejected id=run/{} context={context_id} window={window_id} pane={pane_id:?} reason=chord form target changed pane_closed={pane_closed}",
                crate::host::guest_text::shown(&command.name)
            );
            self.refuse_chord_form(&command.name, reason);
            return;
        }
        let origin = command.input.joined(input.origin);
        log::info!(
            "command: dispatch id=run/{} context={context_id} window={window_id} pane={pane_id:?} chord_origin={:?} submit_origin={:?} origin={origin:?}",
            crate::host::guest_text::shown(&command.name),
            command.input,
            input.origin,
        );
        command.input = origin;
        command.args = input.args;
        self.pending_user_commands.push(command);
        self.ctx.request_repaint();
    }

    /// A chord-opened form's refusal: one sentence naming the command and
    /// why, telling the person to press the chord again, since no palette is
    /// behind the form.
    pub(super) fn refuse_chord_form(&mut self, name: &str, reason: &str) {
        self.attention_queue.transient_hint = Some((
            format!("{name} did not run because {reason}; press the chord again."),
            std::time::Instant::now(),
        ));
    }

    pub(super) fn open_binding_config(&mut self, command: &PaletteCommand) {
        let Some(entry) = command.palette_entry() else {
            return;
        };
        let id = entry.id;
        let path = crate::config::ensure_config_file();
        self.open_config_in_editor(path.clone());
        if let Some(editor) = self
            .focused_pane_id()
            .and_then(|pane| self.windows[self.active_window].panes.get_mut(&pane))
            .and_then(|pane| pane.as_view_mut())
            .and_then(|view| match &mut view.runtime {
                crate::host::pane::ViewRuntime::Builtin(editor) => Some(editor),
                _ => None,
            })
        {
            editor.show_binding_hint_for(&path, id);
        }
        log::info!("command: opened binding config id={id}");
    }

    #[cfg(test)]
    pub(super) fn run_palette_selection(&mut self, id: CommandRowId) {
        let invocation = self.palette_invocation();
        self.run_palette_selection_with_input(id, Some(&invocation), Default::default());
    }

    /// Execute a Commands-stop row with its captured activation.
    fn run_palette_selection_with_input(
        &mut self,
        id: CommandRowId,
        invocation: Option<&PaletteInvocation>,
        input: ActivationInput<crate::host::context::PaneCwd>,
    ) {
        #[cfg(test)]
        palette_test_log::activated(id.key());
        // Bounded: the result kind only, never the query or row text.
        let kind = match &id {
            CommandRowId::Command(_) => "command",
            CommandRowId::Focus(_) => "focus",
            CommandRowId::Unavailable(_) => "unavailable",
            CommandRowId::Note(_) => "note",
            CommandRowId::UpdateReady(_) => "update-ready",
        };
        log::info!("palette: running {kind} result");
        match id {
            CommandRowId::Command(command) => {
                self.dispatch_palette_action(command, invocation, input);
            }
            CommandRowId::UpdateReady(version) => {
                if self.update_status.ready() == Some(version.as_str()) {
                    self.dispatch_palette_action(
                        PaletteCommand::RestartToUpdate,
                        invocation,
                        input,
                    );
                } else {
                    log::info!("palette: v{version} is no longer the ready update");
                }
            }
            CommandRowId::Focus(target) => self.focus_palette_target(target),
            CommandRowId::Unavailable(name) => {
                log::warn!("palette: parked context '{name}' has no live window to restore");
            }
            CommandRowId::Note(path) => {
                if let Some(pane_id) = self.find_open_note_pane(&path) {
                    log::info!("palette: note already open in pane {pane_id}, navigating");
                    self.pane_navigate(pane_id);
                } else if let Err(error) = self.open_text_editor_at_path(path) {
                    log::error!("palette: opening a note in a new pane failed: {error}");
                }
            }
        }
    }

    fn dispatch_palette_action(
        &mut self,
        command: PaletteCommand,
        invocation: Option<&PaletteInvocation>,
        input: ActivationInput<crate::host::context::PaneCwd>,
    ) {
        let ctx = self.ctx.clone();
        if let Some(invocation) = invocation {
            self.dispatch_registered_action(command, &ctx, invocation, input);
        } else {
            self.dispatch_input_action(command, &ctx, input.origin);
        }
    }

    #[cfg(test)]
    pub(super) fn run_palette_command(&mut self, command: PaletteCommand) {
        let ctx = self.ctx.clone();
        self.dispatch_host_action(command, &ctx);
    }

    /// Existing UI entry points shared by palette and keyboard dispatch.
    pub(crate) fn run_registered_command_ui(
        &mut self,
        command: PaletteCommand,
        invocation: &PaletteInvocation,
    ) {
        if matches!(command, PaletteCommand::UiUpcycle(_)) && self.plugin_blocked("cli-renderer") {
            return;
        }
        match command {
            PaletteCommand::UiUpcycle(binary) => match crate::cli::registry::lookup(binary) {
                Ok(descriptor) => {
                    let root = invocation
                        .commands_workspace
                        .as_ref()
                        .unwrap_or(&invocation.context_root)
                        .clone();
                    log::info!("palette: UI upcycle opening curated CLI '{binary}'");
                    self.open_builtin_view_pane(
                        Box::new(
                            crate::render::cli_renderer_view::CliRendererView::from_descriptor(
                                descriptor,
                            ),
                        ),
                        crate::app::permissions::PluginPermissions::builtin(),
                        root,
                        None,
                        None,
                        None,
                    );
                }
                Err(error) => {
                    log::error!("palette: UI upcycle '{binary}' descriptor failed: {error}")
                }
            },
            PaletteCommand::OpenAttention => {
                self.open_attention_queue_list();
                log::info!(
                    "attention_queue: opened source=palette-needs-attention items={}",
                    self.attention_queue.items.len()
                );
            }
            PaletteCommand::StatePreset(preset) => {
                let result =
                    crate::config::edit::edit_config_file(&crate::config::config_path(), |doc| {
                        crate::config::edit::set_value(
                            doc,
                            &["theme", "state_preset"],
                            preset.into(),
                        )
                    });
                match result {
                    Ok(()) => {
                        log::info!("settings: state preset={preset}");
                        self.reload_config_after_global_save(
                            &invocation.context_root,
                            "theme.state_preset",
                        );
                    }
                    Err(error) => log::error!("settings: state preset failed: {error}"),
                }
            }
            PaletteCommand::OpenGlobalConfig => {
                let path = crate::config::ensure_config_file();
                log::info!("palette: opening global config at {}", path.display());
                self.open_config_in_editor(path);
            }
            PaletteCommand::OpenWorkspaceConfig => {
                let Some(root) = &invocation.config_workspace else {
                    return;
                };
                log::info!("palette: opening workspace config at {}", root.display());
                let path = crate::config::ensure_workspace_config_file(root);
                self.open_config_in_editor(path);
            }
            PaletteCommand::OpenGlobalCommands => {
                let path = crate::cli::ensure_commands_file(None);
                log::info!("palette: opening global commands at {}", path.display());
                self.open_config_in_editor_with_cwd(path, None);
            }
            // The repo is the one the palette runs commands from; a repo with
            // no channel dir yet resolves to none, so it is the active context
            // root, the same repo "Open config: this repo" opens.
            PaletteCommand::OpenWorkspaceCommands => {
                let Some(root) = invocation
                    .commands_workspace
                    .clone()
                    .or_else(|| invocation.config_workspace.clone())
                else {
                    return;
                };
                let path = crate::cli::ensure_commands_file(Some(&root));
                log::info!("palette: opening workspace commands at {}", path.display());
                self.open_config_in_editor_with_cwd(path, Some(root));
            }
            PaletteCommand::SwitchCommandsScope => {
                self.switch_commands_editor_scope(
                    invocation.focus.window_id,
                    invocation.focus.pane_id,
                );
            }
            PaletteCommand::CheckForUpdates => {
                log::info!("palette: check for updates");
                self.start_update_check(crate::host::update_status::CheckMode::Manual);
                if !self.show_changelog {
                    self.toggle_changelog();
                }
            }
            PaletteCommand::RestartToUpdate => self.offer_update_restart("palette"),
            // No selection means nothing to close: never fall back to the
            // focused pane, which may be the pane under the pointer.
            PaletteCommand::CloseSelectedPanes => {
                if !self.start_close_captured_selection(
                    invocation.focus.window_id,
                    invocation.selection.as_ref(),
                    "palette_close_selected",
                ) {
                    log::info!("palette: close selected panes found no selection");
                    self.attention_queue.transient_hint =
                        Some(("No panes are selected.".into(), std::time::Instant::now()));
                }
            }
            PaletteCommand::SetupCli => match crate::cli::setup::setup_external_shell(true) {
                Ok(report) => {
                    log::info!(
                        "palette: SetupCli installed {} at {} (rc_files={:?})",
                        report.cli_name,
                        report.shim_path.display(),
                        report.modified_rc_files
                    );
                }
                Err(error) => log::error!("palette: SetupCli failed: {error}"),
            },
            other => unreachable!("unsupported registered UI action: {}", other.command_id()),
        }
    }

    pub(crate) fn active_config_workspace_root(&self) -> Option<std::path::PathBuf> {
        // A workspace root is the context's own root directory; the channel dir
        // is created on first open. A root whose repo config would be the global
        // file (HOME) is not a repo.
        let root = &self.router.active().root;
        (root.is_dir()
            && crate::config::workspace_config_path(root) != crate::config::config_path())
        .then(|| root.clone())
    }

    pub(crate) fn run_registered_app(
        &mut self,
        id: &str,
        source: crate::app::registry::RegistrySource,
        invocation: &PaletteInvocation,
    ) {
        let command_id = format!("view/{}", crate::host::guest_text::shown(id));
        if !self.check_palette_invocation(
            &command_id,
            crate::host::guest_text::shown(id).as_ref(),
            invocation,
        ) {
            return;
        }
        if let Err(reason) = self.launch_discovered_app(
            self.active_window,
            id,
            source,
            invocation.commands_workspace.as_deref(),
        ) {
            log::info!(
                "command: rejected id={command_id} context={} window={} pane={:?} reason=app launch refused",
                invocation.focus.context_id,
                invocation.focus.window_id,
                invocation.focus.pane_id,
            );
            self.attention_queue.transient_hint = Some((reason, std::time::Instant::now()));
        }
    }

    /// Resolve a stable palette target against current host state, then focus
    /// it. Collection never leaks a mutable window index into execution.
    /// Sanctioned cross-context focus path (also used by the `[launch] on_launch`
    /// resolver, #0336) — it switches the sidebar context via `switch_workspace`
    /// rather than mutating `active_window` mid-spawn.
    pub(super) fn focus_palette_target(&mut self, target: PaletteFocusTarget) {
        let Some(ctx_idx) = self.windows.iter().position(|window| {
            window.window_id == target.window_id && window.context_id == target.context_id
        }) else {
            log::warn!(
                "palette: target context={} window={} disappeared before focus",
                target.context_id,
                target.window_id
            );
            return;
        };
        log::info!(
            "palette: focus target context={} window={} pane={:?}",
            target.context_id,
            target.window_id,
            target.pane_id
        );
        if let Some(ctx_idx_sidebar) = self.router.position(|c| c.context_id == target.context_id) {
            if self.router.get(ctx_idx_sidebar).parked {
                // Parking keeps windows alive. Reuse the established unpark
                // transition before targeting this row's specific window/pane
                // so agent and ordinary-pane results restore consistently.
                self.unpark_context(ctx_idx_sidebar);
            } else if ctx_idx_sidebar != self.router.active_idx() {
                // switch_workspace → pick_active_context_from_workspace sets
                // active_window based on context_active_window. We override it
                // immediately below.
                self.switch_workspace(ctx_idx_sidebar);
            }
        }
        self.active_window = ctx_idx;
        self.windows[ctx_idx].zoomed_pane = None;
        let ctx_id = self.router.active().context_id;
        self.context_active_window.insert(ctx_id, target.window_id);
        self.record_context_visit(target.window_id);

        // Focus the specific pane if requested — find its TileId in the tree.
        if let Some(pid) = target.pane_id {
            let win = &mut self.windows[ctx_idx];
            if let Some(tile_id) = win.tree.tiles.find_pane(&pid) {
                // navigate_to, not a bare assignment: a pane in an inactive
                // tab must become the visible tab (stint 1230).
                win.navigate_to(tile_id);
            }
        }
    }

    /// Compatibility adapter for non-palette callers that still resolve a
    /// window by index. Palette rows must use `focus_palette_target` instead.
    pub(crate) fn jump_to_context(
        &mut self,
        window_index: usize,
        window_id: u64,
        pane_id: Option<u64>,
    ) {
        let Some(context_id) = self
            .windows
            .get(window_index)
            .map(|window| window.context_id)
        else {
            log::warn!("palette: window index {window_index} disappeared before context focus");
            return;
        };
        self.focus_palette_target(PaletteFocusTarget {
            context_id,
            window_id,
            pane_id,
        });
    }
}
