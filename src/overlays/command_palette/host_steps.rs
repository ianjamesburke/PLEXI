//! Executing a saved command's host steps.

use super::*;

impl PlexiApp {
    pub(in crate::overlays) fn execute_host_step(
        &mut self,
        command: &PendingUserCommand,
        rendered: &str,
        parsed: &crate::cli::ParsedStep,
        ws_root: Option<&std::path::Path>,
        default_pane_id: Option<u64>,
    ) -> HostStepOutcome {
        if self.user_command_window(command).is_none() {
            return step_failed(
                1,
                "the invoking pane, window, or context is no longer available",
            );
        }
        match parsed {
            crate::cli::ParsedStep::PlexiCli(argv) => {
                self.execute_host_cli_step(command, argv, ws_root, default_pane_id)
            }
            crate::cli::ParsedStep::Shell(_) if command.input != InputOrigin::Human => {
                // It would run as a child of the host, under no pane's grant.
                log::info!(
                    "user_command: refused shell step name={} origin=injected_input",
                    command.name
                );
                step_failed(1, "injected input cannot run a shell step")
            }
            crate::cli::ParsedStep::Shell(sh) => {
                log::info!(
                    "user_command: shell step off logic name={} command_chars={}",
                    command.name,
                    rendered.chars().count()
                );
                spawn_process_step(
                    StepProgram::Shell(sh),
                    ws_root,
                    default_pane_id,
                    std::sync::Arc::clone(&self.ui_wake),
                )
            }
        }
    }

    fn resolve_host_pane_target(&self, target: &crate::cli::PaneTarget) -> Option<u64> {
        let q = target.as_str().trim();
        if let Ok(id) = q.parse::<u64>() {
            return Some(id);
        }
        let candidates: Vec<(u64, String)> = self
            .windows
            .iter()
            .flat_map(|w| w.panes.iter())
            .map(|(&id, pane)| {
                let title = match pane {
                    crate::host::pane::Pane::Terminal(t) => {
                        t.name.clone().unwrap_or_else(|| "terminal".to_string())
                    }
                    crate::host::pane::Pane::View(a) => a.name.clone(),
                    crate::host::pane::Pane::Portal(_) => String::new(),
                };
                (id, title)
            })
            .collect();
        crate::cli::resolve_target_from_candidates("pane", q, &candidates).ok()
    }

    /// The pane a step names, or why it names none.
    fn step_pane_target(&self, target: &crate::cli::PaneTarget) -> Result<u64, HostStepOutcome> {
        self.resolve_host_pane_target(target)
            .ok_or_else(|| step_failed(1, format!("no pane matches '{}'", target.as_str())))
    }

    /// Dispatch a host request whose answer this step waits for. The host
    /// answers through `rpc::write_response` into an in-process reply, the
    /// same path that answers a CLI caller, so the step sees the verb's real
    /// result. A verb that answers later (an approval, a confirmation) parks
    /// the run until it does.
    fn host_step_request(
        &mut self,
        command: &PendingUserCommand,
        verb: &'static str,
        on_load: Vec<String>,
        request: impl FnOnce(String) -> plexi_protocol::HostRequest,
    ) -> HostStepOutcome {
        let wake = std::sync::Arc::clone(&self.ui_wake);
        let reply = crate::rpc::InProcessReply::open(verb, move || wake.wake("user_command_reply"));
        let request = request(reply.token().to_owned());
        let origin = crate::broker::caller::RequestOrigin::from_input(command.input);
        self.handle_pane_ipc_request(origin, request);
        let step = ReplyStep::new(reply, verb, on_load);
        match step.take() {
            Some(answer) => self.reply_step_outcome(command, step, &answer).0,
            None => {
                log::info!(
                    "user_command: step waits for the host's answer name={} verb={verb}",
                    command.name
                );
                HostStepOutcome::Running(ParkedStep::Reply(step))
            }
        }
    }

    /// What a host verb's answer means for the step that sent it, and the
    /// pane the answer names.
    pub(crate) fn reply_step_outcome(
        &self,
        command: &PendingUserCommand,
        step: ReplyStep,
        answer: &[u8],
    ) -> (HostStepOutcome, Option<u64>) {
        let verb = step.verb();
        let value: serde_json::Value = match serde_json::from_slice(answer) {
            Ok(value) => value,
            Err(error) => {
                log::error!(
                    "user_command: unreadable {verb} answer name={}: {error}",
                    command.name
                );
                return (
                    step_failed(1, format!("Plexi's answer to {verb} could not be read")),
                    None,
                );
            }
        };
        if let Some(error) = value.get("error") {
            let reason = error
                .as_str()
                .map_or_else(|| error.to_string(), str::to_string);
            return (step_failed(1, reason), None);
        }
        let pane = value.get("pane_id").and_then(serde_json::Value::as_u64);
        let on_load = step.into_on_load();
        if on_load.is_empty() {
            return (HostStepOutcome::Exited(StepExit::ok()), pane);
        }
        if pane.is_none() {
            log::warn!(
                "user_command: {verb} answered without a pane id for its on-load steps name={}",
                command.name
            );
        }
        (
            HostStepOutcome::Nested {
                steps: on_load,
                pane,
            },
            pane,
        )
    }

    fn execute_host_cli_step(
        &mut self,
        command: &PendingUserCommand,
        argv: &[String],
        ws_root: Option<&std::path::Path>,
        default_pane_id: Option<u64>,
    ) -> HostStepOutcome {
        use crate::cli::args::{Cli, Commands, FileCmd, PaneCmd, ViewCmd};
        use clap::Parser;

        let cli = match Cli::try_parse_from(argv) {
            Ok(c) => c,
            Err(e) => {
                log::warn!(
                    "user_command: invalid CLI step argc={} error_kind={:?}",
                    argv.len(),
                    e.kind()
                );
                let reason = e
                    .to_string()
                    .lines()
                    .map(|line| line.trim().trim_start_matches("error: "))
                    .find(|line| !line.is_empty())
                    .unwrap_or("the step is not a valid plexi command")
                    .to_string();
                return step_failed(2, reason);
            }
        };

        let layout_from_dir = |down: bool,
                               left: bool,
                               up: bool,
                               right: bool,
                               tab: bool,
                               window: bool,
                               overlay: bool|
         -> Option<String> {
            if down {
                Some("split_v".to_string())
            } else if left {
                Some("split_left".to_string())
            } else if up {
                Some("split_above".to_string())
            } else if right {
                Some("split_h".to_string())
            } else if tab {
                Some("tab".to_string())
            } else if window {
                Some("new_window".to_string())
            } else if overlay {
                Some("overlay".to_string())
            } else {
                None
            }
        };

        let origin = crate::broker::caller::RequestOrigin::from_input(command.input);
        // Only a human may launch a child. It has no pane grant, even
        // when its placement and argument defaults refer to a pane.
        let spawn = |open_without_from: bool| {
            if command.input != InputOrigin::Human {
                log::info!(
                    "user_command: refused Plexi child name={} origin=injected_input",
                    command.name
                );
                return step_failed(1, "injected input cannot run a Plexi child process");
            }
            let args = &argv[1..];
            let mut anchored;
            // A child of the host is an external socket peer. File open
            // needs an explicit anchor, which only makes sense on this host.
            let args = match default_pane_id {
                Some(pane)
                    if open_without_from
                        && cli
                            .socket
                            .as_ref()
                            .is_none_or(|path| *path == crate::platform::ipc::endpoint_path()) =>
                {
                    anchored = args.to_vec();
                    let at = args
                        .iter()
                        .position(|arg| arg == "--")
                        .unwrap_or(args.len());
                    anchored.splice(at..at, ["--from".into(), pane.to_string()]);
                    &anchored[..]
                }
                _ => args,
            };
            log::info!(
                "user_command: Plexi child name={} argc={}",
                command.name,
                args.len()
            );
            spawn_process_step(
                StepProgram::Plexi(args),
                ws_root,
                default_pane_id,
                std::sync::Arc::clone(&self.ui_wake),
            )
        };
        match cli.command {
            Some(Commands::Pane { cmd }) => match cmd {
                PaneCmd::New {
                    cmd,
                    name,
                    down,
                    left,
                    up,
                    right,
                    tab,
                    window,
                    overlay,
                    from,
                    ephemeral,
                    no_focus,
                    cwd,
                    worktree,
                    result_schema,
                    on_load,
                    extra_args,
                    agent,
                    boot_timeout,
                } => {
                    let from_id = match from {
                        Some(ref t) => match self.step_pane_target(t) {
                            Ok(id) => Some(id),
                            Err(failed) => return failed,
                        },
                        None => None,
                    };
                    let layout = Some(
                        layout_from_dir(down, left, up, right, tab, window, overlay)
                            .unwrap_or_else(|| "split_h".to_string()),
                    );
                    let plugin_id =
                        (cmd.as_deref() == Some("agents") && agent.is_none()).then_some("agents");
                    let is_plugin = plugin_id.is_some();
                    let type_id = if let Some(a) = plugin_id {
                        a.to_string()
                    } else {
                        "terminal".to_string()
                    };
                    let args: Vec<String> = if is_plugin {
                        extra_args
                    } else if let Some(c) = cmd {
                        let joined = std::iter::once(c.as_str())
                            .chain(extra_args.iter().map(String::as_str))
                            .collect::<Vec<_>>()
                            .join(" ");
                        vec![joined]
                    } else {
                        Vec::new()
                    };
                    let parsed_result_schema = match result_schema.as_deref() {
                        Some(spec) => {
                            let base = cwd
                                .as_deref()
                                .map(std::path::PathBuf::from)
                                .or_else(|| ws_root.map(std::path::Path::to_path_buf));
                            match crate::host::pane_result::parse_schema_spec(spec, base.as_deref())
                            {
                                Ok(s) => Some(s),
                                Err(error) => return step_failed(1, error.to_string()),
                            }
                        }
                        None => None,
                    };
                    let source_context = command.invocation.focus.context_id;
                    self.host_step_request(command, "spawn_pane", on_load, |token| {
                        plexi_protocol::HostRequest::SpawnPane {
                            type_id,
                            layout,
                            args,
                            from_pane_id: from_id.or(default_pane_id),
                            request_id: None,
                            response_file: Some(token),
                            ephemeral,
                            cwd: cwd.or_else(|| ws_root.map(|p| p.to_string_lossy().into_owned())),
                            no_focus,
                            path: None,
                            workspace_root: ws_root.map(|p| p.to_string_lossy().into_owned()),
                            target_context: default_pane_id.is_none().then_some(source_context),
                            context_name: None,
                            name,
                            agent,
                            boot_timeout_secs: boot_timeout,
                            worktree,
                            result_schema: parsed_result_schema,
                        }
                    })
                }
                PaneCmd::Name { first, second } => {
                    let (pane_id, name) = match second {
                        Some(title) => {
                            let target = crate::cli::PaneTarget::from(first);
                            match self.step_pane_target(&target) {
                                Ok(id) => (Some(id), title),
                                Err(failed) => return failed,
                            }
                        }
                        None => (None, first),
                    };
                    let Some(pid) = pane_id.or(default_pane_id) else {
                        return step_failed(1, "there is no pane to name");
                    };
                    let exists = self.windows.iter().any(|w| w.panes.contains_key(&pid));
                    if !exists {
                        return step_failed(1, format!("pane {pid} is not open"));
                    }
                    self.handle_pane_ipc_request(
                        origin.clone(),
                        plexi_protocol::HostRequest::SetPaneTitle { pane_id: pid, name },
                    );
                    HostStepOutcome::Exited(StepExit::ok())
                }
                PaneCmd::Focus {
                    pane_id, forward, ..
                } => {
                    let Some(target) = pane_id else {
                        if forward {
                            self.step_focus_history_forward();
                        } else {
                            self.step_focus_history_back();
                        }
                        return HostStepOutcome::Exited(StepExit::ok());
                    };
                    let pane_id = match self.step_pane_target(&target) {
                        Ok(id) => id,
                        Err(failed) => return failed,
                    };
                    let exists = self.windows.iter().any(|w| w.panes.contains_key(&pane_id));
                    if !exists {
                        return step_failed(1, format!("pane {pane_id} is not open"));
                    }
                    self.handle_pane_ipc_request(
                        origin.clone(),
                        plexi_protocol::HostRequest::FocusPane { pane_id },
                    );
                    HostStepOutcome::Exited(StepExit::ok())
                }
                PaneCmd::Close { pane_id } => {
                    let resolved_id = match pane_id {
                        Some(ref t) => match self.step_pane_target(t) {
                            Ok(id) => Some(id),
                            Err(failed) => return failed,
                        },
                        None => None,
                    };
                    let Some(pid) = resolved_id.or(default_pane_id) else {
                        return step_failed(1, "there is no pane to close");
                    };
                    self.host_step_request(command, "close_pane", Vec::new(), |token| {
                        plexi_protocol::HostRequest::ClosePane {
                            pane_id: pid,
                            response_file: Some(token),
                        }
                    })
                }
                PaneCmd::Send {
                    pane_id,
                    text,
                    submit,
                    paste,
                    operation_id,
                } => {
                    let pane_id = match self.step_pane_target(&pane_id) {
                        Ok(id) => id,
                        Err(failed) => return failed,
                    };
                    self.host_step_request(command, "send_to_pane", Vec::new(), |token| {
                        plexi_protocol::HostRequest::SendToPane {
                            generated_operation_id: false,
                            pane_id,
                            text,
                            submit,
                            paste,
                            response_file: Some(token),
                            operation_id,
                        }
                    })
                }
                PaneCmd::Key { pane_id, key } => {
                    let pane_id = match self.step_pane_target(&pane_id) {
                        Ok(id) => id,
                        Err(failed) => return failed,
                    };
                    self.host_step_request(command, "key_pane", Vec::new(), |token| {
                        plexi_protocol::HostRequest::KeyPane {
                            pane_id,
                            key,
                            response_file: Some(token),
                        }
                    })
                }
                _ => spawn(false),
            },
            Some(Commands::Agent {
                cmd:
                    crate::cli::args::AgentCmd::Start {
                        name: agent_name,
                        message,
                        prompt,
                        cwd,
                    },
            }) => {
                let admitted =
                    match crate::app::agent_open::admit_agent_mesh_route("palette agent start") {
                        Ok(admitted) => admitted,
                        Err(error) => return step_failed(1, error),
                    };
                let eff_cwd = cwd
                    .as_deref()
                    .map(std::path::PathBuf::from)
                    .or_else(|| ws_root.map(std::path::Path::to_path_buf))
                    .unwrap_or_else(|| command.invocation.context_root.clone());
                let task_str = message.or(prompt);
                let payload = match crate::cli::agent::agent_start_payload(
                    &agent_name,
                    &eff_cwd,
                    task_str.as_deref(),
                    &[],
                ) {
                    Ok(payload) => payload,
                    Err(error) => return step_failed(1, error.to_string()),
                };
                let req = match serde_json::from_value::<plexi_protocol::HostRequest>(payload) {
                    Ok(req) => req,
                    Err(error) => {
                        return step_failed(1, format!("the agent request is invalid: {error}"))
                    }
                };
                let reply =
                    self.agent_spawn_reply_admitted(&origin, default_pane_id, &req, admitted, None);
                if let Some(error) = reply.get("error").and_then(serde_json::Value::as_str) {
                    return step_failed(1, error);
                }
                HostStepOutcome::Exited(StepExit::ok())
            }
            Some(Commands::Agent {
                cmd: crate::cli::args::AgentCmd::Open { name, cwd },
            }) => {
                let eff_cwd = cwd
                    .as_deref()
                    .map(std::path::PathBuf::from)
                    .or_else(|| ws_root.map(std::path::Path::to_path_buf))
                    .unwrap_or_else(|| command.invocation.context_root.clone());
                // The entire saved command now runs in logic, so admission
                // and resolution can finish before the next step executes.
                match self.open_named_agent(&name, &eff_cwd, default_pane_id, &origin) {
                    Ok(_) => HostStepOutcome::Exited(StepExit::ok()),
                    Err(error) => step_failed(1, error),
                }
            }
            Some(Commands::Agent {
                cmd:
                    crate::cli::args::AgentCmd::Spawn {
                        name,
                        task,
                        work_ref,
                        subcontext,
                        ephemeral,
                        from,
                        cwd,
                    },
            }) => {
                let admitted =
                    match crate::app::agent_open::admit_agent_mesh_route("palette agent spawn") {
                        Ok(admitted) => admitted,
                        Err(error) => return step_failed(1, error),
                    };
                let eff_cwd = cwd
                    .as_deref()
                    .map(std::path::PathBuf::from)
                    .or_else(|| ws_root.map(std::path::Path::to_path_buf))
                    .unwrap_or_else(|| command.invocation.context_root.clone());
                let from_id = match from {
                    Some(ref target) => match self.step_pane_target(target) {
                        Ok(id) => Some(id),
                        Err(failed) => return failed,
                    },
                    None => default_pane_id,
                };
                let mut payload = match crate::cli::agent::agent_spawn_payload(
                    &name,
                    &eff_cwd,
                    (!task.is_empty()).then_some(task.as_str()),
                    subcontext.as_deref(),
                    ephemeral.then_some(true),
                    &[],
                ) {
                    Ok(payload) => payload,
                    Err(error) => return step_failed(1, error.to_string()),
                };
                if let Err(error) =
                    crate::cli::agent::attach_work_ref(&mut payload, work_ref.as_deref())
                {
                    return step_failed(2, error);
                }
                let req = match serde_json::from_value::<plexi_protocol::HostRequest>(payload) {
                    Ok(req) => req,
                    Err(error) => {
                        return step_failed(1, format!("the agent request is invalid: {error}"))
                    }
                };
                let reply = self.agent_spawn_reply_admitted(&origin, from_id, &req, admitted, None);
                if let Some(error) = reply.get("error").and_then(serde_json::Value::as_str) {
                    return step_failed(1, error);
                }
                HostStepOutcome::Exited(StepExit::ok())
            }
            Some(Commands::View {
                cmd:
                    ViewCmd::Open {
                        type_id,
                        mcp,
                        cli: cli_flag,
                        extra_args,
                        down,
                        left,
                        up,
                        right,
                        tab,
                        window,
                        split,
                        from,
                    },
            }) => {
                let from_id = match from {
                    Some(ref t) => match self.step_pane_target(t) {
                        Ok(id) => Some(id),
                        Err(failed) => return failed,
                    },
                    None => None,
                };
                let layout = match split.as_deref() {
                    Some("down") => Some("split_v".to_string()),
                    Some("right") => Some("split_h".to_string()),
                    Some("left") => Some("split_left".to_string()),
                    Some("up") => Some("split_above".to_string()),
                    Some("tab") => Some("tab".to_string()),
                    Some("window") => Some("new_window".to_string()),
                    Some(other) => {
                        return step_failed(1, format!("'{other}' is not a split direction"))
                    }
                    None => layout_from_dir(down, left, up, right, tab, window, false),
                };
                let (target_type_id, target_args) = if let Some(tid) = type_id {
                    (tid, extra_args)
                } else if !mcp.is_empty() {
                    ("mcp-renderer".to_string(), mcp)
                } else if let Some(bin) = cli_flag {
                    ("cli-renderer".to_string(), vec![bin])
                } else {
                    return step_failed(1, "view open needs an app, --mcp or --cli");
                };
                let source_context = command.invocation.focus.context_id;
                self.host_step_request(command, "spawn_pane", Vec::new(), |token| {
                    plexi_protocol::HostRequest::SpawnPane {
                        type_id: target_type_id,
                        layout,
                        args: target_args,
                        from_pane_id: from_id.or(default_pane_id),
                        request_id: None,
                        response_file: Some(token),
                        ephemeral: false,
                        cwd: ws_root.map(|p| p.to_string_lossy().into_owned()),
                        no_focus: false,
                        path: None,
                        workspace_root: ws_root.map(|p| p.to_string_lossy().into_owned()),
                        target_context: default_pane_id.is_none().then_some(source_context),
                        context_name: None,
                        name: None,
                        agent: None,
                        boot_timeout_secs: None,
                        worktree: None,
                        result_schema: None,
                    }
                })
            }
            Some(
                Commands::Open(args)
                | Commands::File {
                    cmd: FileCmd::Open(args),
                },
            ) => spawn(args.from.is_none()),
            Some(_) => spawn(false),
            None => step_failed(2, "a saved step needs a Plexi subcommand"),
        }
    }
}
