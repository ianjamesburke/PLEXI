//! Queuing and dispatching saved commands.

use super::*;

/// POSIX single-quote a shell argument: wrap in `'…'` and escape embedded
/// single quotes as `'\''`. Command names are usually bare identifiers, but
/// global script filenames may contain spaces.
pub(super) fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The `plexi run` line a shell runs for a saved command, with its arguments
/// after `--`.
fn plexi_run_line(name: &str, args: &[String]) -> String {
    std::iter::once(format!("plexi run {}", shell_single_quote(name)))
        .chain((!args.is_empty()).then(|| "--".to_owned()))
        .chain(args.iter().map(|arg| shell_single_quote(arg)))
        .collect::<Vec<_>>()
        .join(" ")
}

impl PlexiApp {
    pub(super) fn commands_workspace_root_at_focus(&self) -> Option<std::path::PathBuf> {
        let win = &self.windows[self.active_window];
        let focused_tile = win
            .focused_pane
            .or_else(|| win.tree.root.and_then(|r| win.find_first_pane_in(r)));
        focused_tile
            .and_then(|tile_id| win.get_focused_pane_cwd(tile_id))
            .and_then(|cwd| crate::cli::resolve_commands_workspace_root(&cwd))
            .or_else(|| crate::cli::resolve_commands_workspace_root(&self.router.active().root))
    }

    #[cfg(test)]
    pub(crate) fn queue_user_command(
        &mut self,
        name: &str,
        scope: Option<crate::cli::UserCommandScope>,
    ) {
        self.queue_user_command_with_args(name, scope, Vec::new());
    }

    /// Queue `name` as the palette does once its argument fields are filled.
    #[cfg(test)]
    pub(crate) fn queue_user_command_with_args(
        &mut self,
        name: &str,
        scope: Option<crate::cli::UserCommandScope>,
        args: Vec<String>,
    ) {
        let mut invocation = self.palette_invocation();
        if invocation.commands_workspace.is_none() {
            invocation.commands_workspace = self.commands_workspace_root_at_focus();
        }
        self.queue_registered_user_command(
            name.into(),
            scope,
            &invocation,
            InputOrigin::Human,
            args,
        );
    }

    /// Queue the existing step runner with the shared dispatcher's captured target.
    pub(crate) fn queue_registered_user_command(
        &mut self,
        name: String,
        expected_scope: Option<crate::cli::UserCommandScope>,
        invocation: &PaletteInvocation,
        input: InputOrigin,
        args: Vec<String>,
    ) {
        let focus = invocation.focus;
        let source_tile = self
            .windows
            .iter()
            .find(|win| win.window_id == focus.window_id)
            .and_then(|win| match focus.pane_id {
                Some(pane) => win.tree.tiles.find_pane(&pane),
                None => win.tree.root.and_then(|root| win.find_first_pane_in(root)),
            });
        self.pending_user_commands.push(PendingUserCommand {
            name,
            expected_scope,
            invocation: invocation.clone(),
            source_tile,
            input,
            args,
            definition: None,
        });
        self.ctx.request_repaint();
    }

    pub(crate) fn drain_pending_user_commands(&mut self) {
        for command in std::mem::take(&mut self.pending_user_commands) {
            let Some(window) = self.user_command_window(&command).filter(|_| {
                self.context_root_for(command.invocation.focus.context_id)
                    .as_ref()
                    == Some(&command.invocation.context_root)
            }) else {
                self.refuse_saved_command(
                    &command,
                    "The invoking pane, window, or context is no longer available",
                );
                continue;
            };
            // Every step acts for the input that ran the command.
            let origin = crate::broker::caller::RequestOrigin::from_input(command.input);
            if let Err(reason) = self.resolve_launch_source(&origin, None) {
                self.refuse_saved_command(&command, &reason);
                continue;
            }
            // A palette row already resolved its workspace, including a
            // deliberate global-only lookup. A keyboard binding can resolve
            // from the captured pane in logic without consulting palette state.
            let workspace_root = if command.expected_scope.is_some() {
                command.invocation.commands_workspace.clone()
            } else {
                let win = &self.windows[window];
                let tile = command
                    .invocation
                    .focus
                    .pane_id
                    .and_then(|pane| win.tree.tiles.find_pane(&pane))
                    .or(command.source_tile);
                tile.and_then(|tile| win.get_focused_pane_cwd(tile))
                    .and_then(|cwd| crate::cli::resolve_commands_workspace_root(&cwd))
                    .or_else(|| {
                        crate::cli::resolve_commands_workspace_root(
                            &command.invocation.context_root,
                        )
                    })
                    .or_else(crate::config::adopted_workspace_root)
            };
            match self.run_user_command_at(&command, workspace_root) {
                Ok(()) => {}
                Err(UserCommandRefusal::NotDefined) => self.refuse_saved_command(
                    &command,
                    "The command is no longer defined in the invoking scope",
                ),
                Err(UserCommandRefusal::DefinitionChanged) => {
                    log::info!(
                        "command: rejected id=run/{} context={} window={} pane={:?} reason=chord form definition changed",
                        crate::host::guest_text::shown(&command.name),
                        command.invocation.focus.context_id,
                        command.invocation.focus.window_id,
                        command.invocation.focus.pane_id,
                    );
                    self.refuse_chord_form(
                        &command.name,
                        "its definition changed after its key chord was pressed",
                    );
                }
            }
        }
    }

    fn refuse_saved_command(&mut self, command: &PendingUserCommand, reason: &str) {
        let id = PaletteCommand::RunUserCommand(command.name.clone(), command.expected_scope)
            .command_id();
        log::info!(
            "command: rejected id={} context={} window={} pane={:?} reason={reason}",
            crate::host::guest_text::shown(&id),
            command.invocation.focus.context_id,
            command.invocation.focus.window_id,
            command.invocation.focus.pane_id,
        );
        self.notify_command_refused(&command.name, reason);
    }

    pub(super) fn user_command_window(&self, command: &PendingUserCommand) -> Option<usize> {
        self.router
            .position(|context| context.context_id == command.invocation.focus.context_id)?;
        self.windows.iter().position(|window| {
            window.window_id == command.invocation.focus.window_id
                && window.context_id == command.invocation.focus.context_id
                && command
                    .invocation
                    .focus
                    .pane_id
                    .is_none_or(|pane| window.panes.contains_key(&pane))
        })
    }

    /// Start the saved command `command` names, or say why it did not.
    fn run_user_command_at(
        &mut self,
        command: &PendingUserCommand,
        ws_root: Option<std::path::PathBuf>,
    ) -> Result<(), UserCommandRefusal> {
        let name = command.name.as_str();
        let invoker_pane_id = command.invocation.focus.pane_id;
        let cmd = crate::cli::resolve_user_commands(ws_root.as_deref())
            .into_iter()
            .find(|c| c.name == name);
        if command
            .definition
            .as_ref()
            .is_some_and(|bound| cmd.as_ref() != Some(bound))
        {
            return Err(UserCommandRefusal::DefinitionChanged);
        }
        let Some(cmd) = cmd.filter(|cmd| {
            command
                .expected_scope
                .is_none_or(|scope| cmd.scope == scope)
        }) else {
            return Err(UserCommandRefusal::NotDefined);
        };
        let Some(window) = self.user_command_window(command) else {
            return Err(UserCommandRefusal::NotDefined);
        };
        // Arguments come only from the palette's fields, one value per field.
        // A command that arrives without them (a `[keys]` chord) opens those
        // fields on the invocation the chord captured, so the command acts for
        // the pane the chord was pressed in (stint 1958).
        if command.args.len() != cmd.args.len() {
            self.open_saved_command_form(command, ws_root, cmd);
            return Ok(());
        }
        let ws_root = ws_root.or_else(|| Some(command.invocation.context_root.clone()));
        self.windows[window].clear_zoom();
        let steps: Vec<String> = if !cmd.steps.is_empty() {
            cmd.steps.clone()
        } else if let Some(ref run_line) = cmd.run {
            if matches!(
                crate::cli::parse_step(run_line),
                crate::cli::ParsedStep::PlexiCli(_)
            ) {
                vec![run_line.clone()]
            } else {
                let shell_cmd = if cmd.secrets.is_empty() {
                    crate::cli::substitute_step_args(run_line, &command.args)
                } else {
                    plexi_run_line(name, &command.args)
                };
                let focused = self.dispatch_single_line_user_command(
                    command,
                    &shell_cmd,
                    cmd.split,
                    ws_root.clone(),
                );
                self.mark_workspace_dirty();
                self.start_on_load_run(command, ws_root, cmd.on_load, focused);
                return Ok(());
            }
        } else {
            let shell_cmd = plexi_run_line(name, &command.args);
            let focused = self.dispatch_single_line_user_command(
                command,
                &shell_cmd,
                cmd.split,
                ws_root.clone(),
            );
            self.mark_workspace_dirty();
            self.start_on_load_run(command, ws_root, cmd.on_load, focused);
            return Ok(());
        };

        log::info!(
            "user_command: running '{}' ({} step(s), {} arg(s)) in {:?} (invoker_pane={:?})",
            name,
            steps.len(),
            command.args.len(),
            ws_root,
            invoker_pane_id
        );
        self.start_user_command_run(UserCommandRun::new(
            command.clone(),
            ws_root,
            steps,
            invoker_pane_id,
            cmd.on_load,
        ));
        Ok(())
    }

    /// Open `cmd`'s fields in the palette, bound to `command` as captured:
    /// its pane, window and context, the input that pressed the chord, and
    /// `cmd` itself, resolved from `ws_root`. Submit runs exactly that or
    /// refuses (`submit_chord_form`); Esc closes and runs nothing.
    fn open_saved_command_form(
        &mut self,
        command: &PendingUserCommand,
        ws_root: Option<std::path::PathBuf>,
        cmd: crate::cli::ResolvedUserCommand,
    ) {
        let form = DiscoveredCommand::saved_command(&cmd);
        log::info!(
            "user_command: '{}' needs {} argument(s), opening its fields (context={} window={} pane={:?})",
            command.name,
            cmd.args.len(),
            command.invocation.focus.context_id,
            command.invocation.focus.window_id,
            command.invocation.focus.pane_id,
        );
        let mut bound = command.clone();
        bound.expected_scope = Some(cmd.scope);
        bound.invocation.commands_workspace = ws_root;
        bound.definition = Some(cmd);
        self.open_command_palette_form(
            form,
            command.invocation.clone(),
            PaletteOpener::Chord(Box::new(bound)),
        );
    }

    /// Run a single-line command's `on_load` steps against the pane it ran in.
    fn start_on_load_run(
        &mut self,
        command: &PendingUserCommand,
        ws_root: Option<std::path::PathBuf>,
        on_load: Vec<String>,
        pane: Option<u64>,
    ) {
        if on_load.is_empty() {
            return;
        }
        // No main steps: the hooks are the run's `on_load` frame.
        self.start_user_command_run(UserCommandRun::new(
            command.clone(),
            ws_root,
            Vec::new(),
            pane,
            on_load,
        ));
    }

    fn dispatch_single_line_user_command(
        &mut self,
        command: &PendingUserCommand,
        shell_cmd: &str,
        force_split: bool,
        ws_root: Option<std::path::PathBuf>,
    ) -> Option<u64> {
        let name = &command.name;
        // A shell runs what is typed into it as its owner, so only a person's
        // command is typed into one.
        if !force_split && command.input == InputOrigin::Human {
            if let Some(pane_id) = command
                .invocation
                .focus
                .pane_id
                .filter(|pane| self.idle_shell_pane_id(*pane).is_some())
            {
                log::info!(
                    "user_command: running '{}' in focused idle shell pane {} command_chars={}",
                    name,
                    pane_id,
                    shell_cmd.chars().count()
                );
                self.handle_pane_ipc_request(
                    crate::broker::caller::RequestOrigin::HostUi,
                    plexi_protocol::HostRequest::SendToPane {
                        generated_operation_id: false,
                        pane_id,
                        text: shell_cmd.to_string(),
                        submit: true,
                        paste: false,
                        response_file: None,
                        operation_id: None,
                    },
                );
                return Some(pane_id);
            }
        }
        log::info!(
            "user_command: splitting for '{}' (split={}, command_chars={})",
            name,
            force_split,
            shell_cmd.chars().count()
        );
        let source = self.input_launch_source(command.input)?;
        let win_idx = self.user_command_window(command)?;
        let pane = command.invocation.focus.pane_id?;
        let tile = self.windows[win_idx].tree.tiles.find_pane(&pane)?;
        let target_tile = self.windows[win_idx]
            .find_ancestor_tabs(tile)
            .map_or(tile, |(tabs, _)| tabs);
        let context = self.pane_context_env_for_window(win_idx);
        let launch = self.terminal_launch(
            source,
            context,
            ws_root,
            Some(crate::pane_ops::construct::LaunchCommand {
                command: shell_cmd.to_string(),
                close_on_exit: false,
            }),
        );
        self.spawn_terminal_pane_at(
            crate::pane_ops::create::SplitPlacement {
                win_idx,
                target_tile,
                vertical: true,
                new_pane_first: false,
                keep_focus: false,
            },
            launch,
        )
        .map_err(|error| log::warn!("user_command: terminal not created: {error}"))
        .ok()
    }

    pub(super) fn idle_shell_pane_id(&self, pane_id: u64) -> Option<u64> {
        if self.submit_in_flight(pane_id) {
            return None;
        }
        let pane = self
            .windows
            .iter()
            .find_map(|win| win.panes.get(&pane_id))?;
        if pane.agent().is_some() {
            return None;
        }
        match pane {
            crate::host::pane::Pane::Terminal(t) if t.is_idle_shell() => Some(pane_id),
            _ => None,
        }
    }

    pub(crate) fn focused_pane_id(&self) -> Option<u64> {
        let win = self.windows.get(self.active_window)?;
        let pane_tile = win
            .focused_pane
            .and_then(|t| win.find_first_pane_in(t))
            .or_else(|| win.tree.root.and_then(|r| win.find_first_pane_in(r)))?;
        match win.tree.tiles.get(pane_tile) {
            Some(egui_tiles::Tile::Pane(pane_id)) => Some(*pane_id),
            _ => None,
        }
    }
}
