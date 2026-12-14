//! Host services reached over pane IPC: assistant, permissions, needs-you, secrets, build info.

use crate::app::PlexiApp;
use crate::rpc::write_json_response;
use crate::rpc::write_response;

impl PlexiApp {
    /// Speech changes only local output. A CLI flag never changes the
    /// principal, grants, or tool approval path of a submitted turn.
    fn voice_caller(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
    ) -> Result<(), &'static str> {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        if !crate::host::voice::enabled() {
            return Err("voice_speak_disabled");
        }
        match origin {
            RequestOrigin::Socket(SocketCaller::External(_)) | RequestOrigin::HostUi => Ok(()),
            RequestOrigin::Socket(SocketCaller::Pane(pane))
                if pane.admitted_scope().current().is_ok()
                    && self
                        .terminal_incarnation(pane.terminal_pane)
                        .is_some_and(|terminal| {
                            terminal.is_desktop_granted()
                                && !terminal.is_agent_pane()
                                && terminal.authority().is_some_and(|live| {
                                    std::sync::Arc::ptr_eq(live, &pane.authority)
                                })
                        }) =>
            {
                Ok(())
            }
            _ => Err("permission_denied"),
        }
    }

    pub(super) fn handle_service_request(
        &mut self,
        origin: crate::broker::caller::RequestOrigin,
        cmd: &plexi_protocol::HostRequest,
    ) {
        match cmd {
            plexi_protocol::HostRequest::StopSpeaking { response_file } => {
                let reply = match self.voice_caller(&origin) {
                    Ok(()) => {
                        crate::host::voice::stop_all();
                        serde_json::json!({"ok":true})
                    }
                    Err(error) => {
                        log::info!(
                            "voice_speak: stop refused caller={} reason={error}",
                            origin.class()
                        );
                        serde_json::json!({"ok":false,"error":error})
                    }
                };
                write_json_response(response_file, reply);
            }
            plexi_protocol::HostRequest::SubmitAssistantTurn {
                text,
                request_id,
                response_file,
                pane_id,
                context_id,
                conversation_id,
                join_desktop,
                voice,
                status_for,
                client,
                kind,
            } => {
                if *voice {
                    let allowed = self.voice_caller(&origin).and_then(|()| {
                        if !*join_desktop || conversation_id.is_some() || status_for.is_some() {
                            Err("voice_requires_desktop_submission")
                        } else if !crate::release::feature_enabled(
                            crate::release::ReleaseFeature::Assistant,
                        ) {
                            Err("assistant_disabled")
                        } else {
                            Ok(())
                        }
                    });
                    if let Err(error) = allowed {
                        log::info!(
                            "voice_speak: submit refused caller={} reason={error}",
                            origin.class()
                        );
                        write_json_response(
                            response_file,
                            serde_json::json!({
                                "request_id":request_id,"state":"failed","error":error
                            }),
                        );
                        return;
                    }
                    log::info!("voice_speak: desktop submission caller={}", origin.class());
                }
                let resolved = pane_id.or_else(|| self.ensure_headless_assistant(*context_id));
                let mut submitted = false;
                let mut failure = None;
                for window in &mut self.windows {
                    if context_id.is_some_and(|id| window.context_id != id) {
                        continue;
                    }
                    for (id, pane) in window.panes.iter_mut() {
                        // A spoken turn belongs to the resolved desktop. Never
                        // fall through to a different workspace on a miss.
                        // Untargeted typed sends keep their existing routing.
                        if (*voice || pane_id.is_some()) && resolved != Some(*id) {
                            continue;
                        }
                        let Some(app) = pane.as_view_mut() else {
                            continue;
                        };
                        if app.runtime.type_id() != "assistant" {
                            continue;
                        }
                        submitted = true;
                        if let Err(error) = app.runtime.submit_external_turn(
                            text.clone(),
                            request_id.clone(),
                            response_file.clone(),
                            crate::app::view_trait::ExternalTurnOpts {
                                conversation_id: conversation_id.clone(),
                                join_desktop: *join_desktop,
                                voice: *voice,
                                status_for: status_for.clone(),
                                client: client.clone(),
                                kind: kind.clone(),
                            },
                        ) {
                            failure = Some(error);
                        }
                        break;
                    }
                    if submitted {
                        break;
                    }
                }
                if let Some(error) = failure {
                    write_json_response(
                        response_file,
                        serde_json::json!({"request_id": request_id, "state":"failed", "error":error}),
                    );
                } else if !submitted {
                    write_json_response(
                        response_file,
                        serde_json::json!({"request_id": request_id, "state":"failed", "error":"assistant_pane_not_found"}),
                    );
                }
            }
            plexi_protocol::HostRequest::AgentsDashboard {
                op,
                payload,
                response_file,
            } => {
                log::info!("pane_ipc: kind=command_view op={op}");
                let workspace = payload
                    .get("workspace")
                    .and_then(|v| v.as_str())
                    .map(std::path::PathBuf::from)
                    .or_else(crate::config::active_workspace_root)
                    .unwrap_or_else(|| self.router.active().root.clone());
                let dashboard = crate::release::ReleaseFeature::AgentsDashboard;
                let body = match op.as_str() {
                    // The dashboard experiment gates every read of it at the
                    // host, not only the CLI (Codex 3290 r2). Cancel stays:
                    // it is the documented way to free a stuck agent.
                    "open" | "list" if !crate::release::feature_enabled(dashboard) => {
                        log::info!("command_view: op={op} refused: experiment off");
                        serde_json::json!({
                            "ok": false,
                            "error_code": "experiment_disabled",
                            "error": crate::release::feature_unavailable_text(dashboard),
                        })
                    }
                    "open" | "list" => match self.dashboard_read_permit(&origin, &workspace) {
                        Err(refusal) => refusal.reply(),
                        Ok(permit) if op == "list" => match permit {
                            Some(permit) => crate::host::command_view::read(&permit).unwrap_or_else(
                                |error| {
                                    serde_json::json!({"ok": false, "error_code": "permission_denied", "error": error})
                                },
                            ),
                            None => crate::agent::runs::host_projection(&workspace),
                        },
                        Ok(permit) => {
                            let served = match &permit {
                                Some(permit) => permit.recheck().map(|()| permit.workspace()),
                                None => Ok(workspace.clone()),
                            };
                            match served.and_then(|served| self.open_command_view(&served)) {
                                Ok(pane_id) => serde_json::json!({"ok": true, "pane_id": pane_id}),
                                Err(error) => serde_json::json!({"ok": false, "error": error}),
                            }
                        }
                    },
                    "cancel" => {
                        let run = payload
                            .get("run")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        log::info!("command_view: cancel run={run} caller={}", origin.class());
                        // A socket caller stops only a run it started; the
                        // desktop dashboard stops any (stint 1285).
                        let payload = serde_json::json!({"workspace": workspace, "id": run});
                        let caller = match &origin {
                            crate::broker::caller::RequestOrigin::Socket(_) => {
                                self.agents_caller(&origin, &payload)
                            }
                            _ => Ok(crate::agent::runs::AgentsCaller::Host { ceiling: Vec::new() }),
                        };
                        match caller {
                            Ok(caller) => crate::agent::runs::handle_request(
                                "finish_run",
                                &payload,
                                &caller,
                            ),
                            Err(error) => serde_json::json!({
                                "ok": false, "error_code": "permission_denied", "error": error,
                            }),
                        }
                    }
                    other => serde_json::json!({
                        "ok": false, "error": format!("unknown agents dashboard op {other}"),
                    }),
                };
                write_json_response(response_file, body);
            }
            plexi_protocol::HostRequest::AssistantHostTool {
                name,
                input_json,
                response_file,
            } => {
                log::info!("assistant_host_tool: ipc name={name}");
                let result = self.dispatch_assistant_host_tool(name, input_json, &origin);
                let body = if let Some(error) = result.error.as_deref() {
                    serde_json::json!({
                        "ok": false,
                        "error": error,
                        "error_code": result.error_code,
                        "pending_request_id": result.pending_request_id,
                    })
                } else {
                    let output = result
                        .output_json
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                        .unwrap_or(serde_json::Value::Null);
                    serde_json::json!({"ok": true, "output": output})
                };
                write_json_response(response_file, body);
            }
            plexi_protocol::HostRequest::ResourceLease {
                op,
                name,
                max,
                holder_pid,
                response_file,
            } => {
                let in_lineage = origin
                    .socket_caller()
                    .and_then(crate::broker::caller::SocketCaller::peer)
                    .is_some_and(|peer| peer.has_in_lineage(*holder_pid));
                if !in_lineage || *holder_pid <= 1 {
                    write_json_response(
                        response_file,
                        serde_json::json!({"error": "holder must be a verified caller ancestor", "error_code": "permission_denied"}),
                    );
                } else {
                    if self.resource_leases.is_none() {
                        match crate::host::resource_leases::LeaseService::start() {
                            Ok(service) => self.resource_leases = Some(service),
                            Err(error) => {
                                log::error!("lease: service start failed: {error}");
                                write_json_response(
                                    response_file,
                                    serde_json::json!({"error": error.to_string(), "error_code": "lease_unavailable"}),
                                );
                            }
                        }
                    }
                    if let Some(service) = &self.resource_leases {
                        service.submit(crate::host::resource_leases::LeaseRequest {
                            op: op.clone(),
                            name: name.clone(),
                            max: *max,
                            holder_pid: *holder_pid,
                            response_file: response_file.clone(),
                        });
                    }
                }
            }
            plexi_protocol::HostRequest::ListPermissionRequests { response_file } => {
                self.observe_permissions(&origin, "list", None, None, response_file);
            }
            plexi_protocol::HostRequest::ShowPermissionRequest {
                pending_request_id,
                response_file,
            } => {
                self.observe_permissions(
                    &origin,
                    "show",
                    Some(pending_request_id),
                    None,
                    response_file,
                );
            }
            plexi_protocol::HostRequest::ResolvePermissionRequest {
                pending_request_id,
                choice,
                response_file,
            } => {
                self.observe_permissions(
                    &origin,
                    "resolve",
                    Some(pending_request_id),
                    Some(choice),
                    response_file,
                );
            }
            plexi_protocol::HostRequest::Permissions {
                op,
                id,
                duration,
                response_file,
            } => {
                // No socket caller is human, pane or not (stints 1271, 1285).
                self.permissions_cli_request(
                    &origin,
                    op,
                    id.as_deref(),
                    duration.as_deref(),
                    response_file,
                );
            }
            plexi_protocol::HostRequest::Experiments {
                op,
                name,
                response_file,
            } => {
                self.experiments_cli_request(&origin, op, name.as_deref(), response_file);
            }
            plexi_protocol::HostRequest::CallerContext {
                workspace_cwd,
                response_file,
            } => {
                let pane = origin
                    .socket_caller()
                    .and_then(crate::broker::caller::SocketCaller::pane)
                    .map(|pane| pane.visible_pane);
                let root = pane.and_then(|pane| self.pane_context_authority_root(pane));
                let workspace_error = crate::app::context_scope::caller_scope_error(
                    pane.is_some(),
                    root.as_deref(),
                    workspace_cwd.as_deref(),
                );
                write_json_response(
                    response_file,
                    serde_json::json!({
                        "ok": true,
                        "pane_id": pane,
                        "context_root": root,
                        "workspace_error": workspace_error,
                    }),
                );
            }
            plexi_protocol::HostRequest::FileOpen {
                path,
                cwd,
                from_pane_id,
                placement,
                no_focus,
                create,
                pane_only,
                response_file,
            } => {
                let request = crate::app::file_open::FileOpenRequest {
                    path,
                    cwd: cwd.as_deref().map(std::path::Path::new),
                    from_pane_id: *from_pane_id,
                    placement: *placement,
                    no_focus: *no_focus,
                    create: *create,
                    pane_only: *pane_only,
                };
                self.serve_file_open(&request, &origin, response_file);
            }
            plexi_protocol::HostRequest::ConfigOpen {
                scope,
                response_file,
            } => {
                self.serve_config_open(*scope, &origin, response_file);
            }
            plexi_protocol::HostRequest::ListNeedsYou { response_file } => {
                self.observe_needs_you(&origin, "list", None, None, response_file);
            }
            plexi_protocol::HostRequest::ResolveNeedsYou {
                id,
                approve,
                response_file,
            } => {
                self.observe_needs_you(&origin, "resolve", Some(id), Some(*approve), response_file);
            }
            plexi_protocol::HostRequest::NeedsYouApi {
                op,
                payload,
                response_file,
            } => {
                self.handle_needs_you_api(op, payload, &origin, response_file);
            }
            plexi_protocol::HostRequest::PaneSecretList {
                context,
                response_file,
            } => {
                self.serve_secret_list(context, &origin, response_file);
            }
            plexi_protocol::HostRequest::SecretList {
                cwd,
                global,
                response_file,
            } => {
                self.serve_cwd_secret_list(cwd, *global, &origin, response_file);
            }
            plexi_protocol::HostRequest::OpenrouterSecretStatus { response_file } => {
                self.serve_openrouter_secret_status(&origin, response_file);
            }
            plexi_protocol::HostRequest::SecretGet {
                name,
                global,
                workspace_root,
                response_file,
            } => {
                self.serve_secret_get(
                    name,
                    *global,
                    workspace_root.as_deref(),
                    &origin,
                    response_file,
                );
            }
            plexi_protocol::HostRequest::SecretSet {
                name,
                global,
                workspace_root,
                value,
                route_name,
                response_file,
            } => {
                self.serve_secret_mutation(
                    name,
                    crate::app::secret_get::SecretAsk::workspace(
                        *global,
                        workspace_root.as_deref(),
                    ),
                    &origin,
                    response_file,
                    Some((value.clone(), route_name.clone())),
                );
            }
            plexi_protocol::HostRequest::SecretDelete {
                name,
                global,
                workspace_root,
                response_file,
            } => {
                self.serve_secret_mutation(
                    name,
                    crate::app::secret_get::SecretAsk::workspace(
                        *global,
                        workspace_root.as_deref(),
                    ),
                    &origin,
                    response_file,
                    None,
                );
            }
            plexi_protocol::HostRequest::RunSecrets {
                command,
                cwd,
                workspace_root,
                response_file,
            } => {
                self.serve_secret_bundle(
                    cwd,
                    (command.clone(), workspace_root.clone()),
                    &origin,
                    response_file,
                );
            }
            plexi_protocol::HostRequest::AgentsApi {
                op,
                payload,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=agents_api op={op} caller={}",
                    origin.class()
                );
                // The agent mesh is enforced here, in the host, not only in
                // the CLI (stint 1285).
                if let Err(error) = crate::app::agent_open::admit_agent_mesh_route("AgentsApi") {
                    crate::rpc::write_json_response(
                        response_file,
                        serde_json::json!({"ok": false, "error_code": "feature_unavailable", "error": error}),
                    );
                    return;
                }
                let caller = match self.agents_caller(&origin, payload) {
                    Ok(caller) => caller,
                    Err(error) => {
                        log::info!(
                            "agents_api: op={op} refused caller={}: {error}",
                            origin.class()
                        );
                        crate::rpc::write_json_response(
                            response_file,
                            serde_json::json!({"ok": false, "error_code": "permission_denied", "error": error}),
                        );
                        return;
                    }
                };
                if op == "team_run" {
                    if let Err(error) = self.start_team(payload, &caller, response_file) {
                        log::error!("agent_team: start failed: {error}");
                        crate::rpc::write_json_response(
                            response_file,
                            serde_json::json!({"ok":false,"error":error}),
                        );
                    }
                    return;
                }
                let mut value = crate::agent::runs::handle_request(op, payload, &caller);
                if let Some(port) = crate::app::host_mcp::bound_port() {
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("mcp_port".to_string(), serde_json::json!(port));
                    }
                }
                crate::rpc::write_json_response(response_file, value);
            }
            plexi_protocol::HostRequest::LogMarker {
                source,
                message,
                response_file,
            } => {
                // The host process owns the channel logger, so this is the
                // one place an external driver's marker can reach
                // `~/.plexi-<channel>/plexi.log`.
                let flattened = message.replace(['\n', '\r'], " ");
                log::info!("marker[{source}]: {flattened}");
                if let Some(response_file) = response_file {
                    write_json_response(response_file, serde_json::json!({"ok": true}));
                }
            }
            plexi_protocol::HostRequest::GetBuildInfo { response_file } => {
                log::info!(
                    "host: reporting running build identity {}",
                    env!("PLEXI_BUILD_ID")
                );
                let mut value = crate::distribution::build_info();
                value["pid"] = serde_json::json!(std::process::id());
                // Refusals of raw-bytes verbs carry the error frame, so an
                // unframed reply to one is always a value.
                value["refusals_framed"] = serde_json::json!(true);
                value["core_only"] = serde_json::json!(self.config.core_only.unwrap_or(false));
                write_json_response(response_file, value);
            }
            plexi_protocol::HostRequest::ListPermissions { response_file } => {
                log::info!("pane_ipc: kind=list_permissions response_file={response_file:?}");
                self.handle_list_permissions(&origin, response_file);
            }
            _ => log::error!("pane_ipc: handle_service_request: misrouted request, dropping"),
        }
    }

    /// `ListPermissions` host handler (stint 0017). Writes the permission
    /// inventory JSON documented on the `HostRequest::ListPermissions` variant:
    /// one row per standing broker capability row (`stored: true`) plus one
    /// row per live granted/blocked capability of a running plugin that has no
    /// stored entry (`stored: false`), and the list of running plugin ids.
    fn handle_list_permissions(
        &mut self,
        origin: &crate::broker::caller::RequestOrigin,
        response_file: &str,
    ) {
        use crate::app::permissions::Capability;
        use crate::host::pane::Pane;

        // These rows belong to plugins. A socket caller is no plugin, so it
        // holds none of them; the full inventory is the desktop's (stint 1285).
        if matches!(origin, crate::broker::caller::RequestOrigin::Socket(_)) {
            log::info!(
                "permissions: inventory for a {} caller holds no rows",
                origin.class()
            );
            write_json_response(
                response_file,
                serde_json::json!({"permissions": [], "running": []}),
            );
            return;
        }

        let monitor =
            match crate::broker::gate::PermissionMonitor::for_profile(&self.permission_store_dir) {
                Ok(monitor) => monitor,
                Err(error) => {
                    log::error!("permissions: inventory unavailable: {error}");
                    write_json_response(
                        response_file,
                        serde_json::json!({"error": error.to_string()}),
                    );
                    return;
                }
            };
        let mut rows: Vec<serde_json::Value> = Vec::new();
        let mut stored_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (plugin_id, workspace, capability, decision) in monitor.standing_capability_rows() {
            // Raw WASM import ids are not manifest capabilities; the
            // inventory lists only the latter, as it always has.
            let Ok(cap) = Capability::try_from(capability.as_str()) else {
                continue;
            };
            stored_keys.insert(format!("{plugin_id}::{workspace}::{}", cap.as_str()));
            let state = match decision {
                crate::broker::Decision::Allow => "green",
                crate::broker::Decision::Ask => "yellow",
                crate::broker::Decision::Deny => "red",
            };
            rows.push(serde_json::json!({
                "plugin_id": plugin_id,
                "workspace": workspace,
                "capability": cap.as_str(),
                "state": state,
                "stored": true,
                "sensitive": cap.is_sensitive(),
                "description": cap.description(),
            }));
        }

        let mut running: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for win in &self.windows {
            for pane in win.panes.values() {
                let Pane::View(view_pane) = pane else {
                    continue;
                };
                running.insert(view_pane.manifest_id.clone());
                let workspace = view_pane
                    .workspace_root
                    .canonicalize()
                    .unwrap_or_else(|_| view_pane.workspace_root.clone())
                    .display()
                    .to_string();
                let live = view_pane
                    .permissions
                    .capabilities
                    .iter()
                    .map(|&cap| (cap, "green"))
                    .chain(
                        view_pane
                            .permissions
                            .blocked
                            .iter()
                            .map(|&cap| (cap, "red")),
                    );
                for (cap, state) in live {
                    let key = format!("{}::{}::{}", view_pane.manifest_id, workspace, cap.as_str());
                    if !stored_keys.insert(key) {
                        continue; // already covered by a stored row
                    }
                    rows.push(serde_json::json!({
                        "plugin_id": view_pane.manifest_id,
                        "workspace": workspace,
                        "capability": cap.as_str(),
                        "state": state,
                        "stored": false,
                        "sensitive": cap.is_sensitive(),
                        "description": cap.description(),
                    }));
                }
            }
        }

        let body = serde_json::json!({
            "permissions": rows,
            "running": running.into_iter().collect::<Vec<_>>(),
        })
        .to_string();
        write_response(response_file, body.as_bytes());
    }
}
