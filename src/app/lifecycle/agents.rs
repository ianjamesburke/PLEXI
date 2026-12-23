//! Agent requests: spawn, wait, done, ask, open, reopen.

use crate::app::PlexiApp;
use crate::host::pane_lifecycle::PaneLifecycleEvent;
use crate::host::pane_lifecycle::Provenance;
use crate::host::pane_lifecycle::Source;
use crate::rpc::write_json_response;

impl PlexiApp {
    pub(super) fn handle_agent_request(
        &mut self,
        origin: crate::broker::caller::RequestOrigin,
        cmd: &plexi_protocol::HostRequest,
    ) {
        match cmd {
            plexi_protocol::HostRequest::AgentCall {
                role,
                task,
                call_credential,
                cwd,
                worktree,
                asynchronous,
                handoff,
                response_file,
            } => {
                let result =
                    self.start_agent_tool_call(crate::app::agent_tools::AgentCallRequest {
                        role,
                        task,
                        origin: &origin,
                        credential: call_credential.as_deref(),
                        cwd: cwd.as_deref(),
                        worktree: worktree.as_deref(),
                        asynchronous: *asynchronous,
                        handoff: *handoff,
                        response_file,
                    });
                if let Err(error) = result {
                    log::warn!("agent_call: {error}");
                    write_json_response(
                        response_file,
                        serde_json::json!({"ok":false,"error":error}),
                    );
                }
            }
            plexi_protocol::HostRequest::AgentMessage {
                pane_id,
                text,
                call_credential,
                wait,
                response_file,
            } => {
                let result = self.send_agent_tool_message(
                    *pane_id,
                    text,
                    crate::app::agent_tools::AgentCaller {
                        origin: &origin,
                        credential: call_credential.as_deref(),
                    },
                    *wait,
                    response_file,
                );
                if let Err(error) = result {
                    log::warn!("agent_message: {error}");
                    write_json_response(
                        response_file,
                        serde_json::json!({"ok":false,"error":error}),
                    );
                }
            }
            request @ plexi_protocol::HostRequest::AgentSpawn { response_file, .. } => {
                let payload = self.agent_spawn_reply(&origin, request);
                write_json_response(response_file, payload);
            }
            plexi_protocol::HostRequest::AgentWait {
                pane_ids,
                timeout_secs,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=agent_wait pane_ids={pane_ids:?} timeout_secs={timeout_secs}"
                );
                self.handle_agent_wait(pane_ids.clone(), *timeout_secs, response_file.clone());
            }
            plexi_protocol::HostRequest::AgentDone {
                pane_id,
                result,
                summary,
                response_file,
            } => {
                if let Some(error) = self.foreign_report(&origin, *pane_id) {
                    self.refuse_cross_pane("agent_done", &error, *pane_id, response_file);
                    return;
                }
                let payload =
                    self.complete_agent_pane(*pane_id, result.as_deref(), summary.as_deref());
                let completed = payload["ok"] == true;
                write_json_response(response_file, payload);
                if completed {
                    self.close_completed_ephemeral_child(*pane_id);
                }
            }
            plexi_protocol::HostRequest::AgentNext { response_file } => {
                let pane_id = self.next_blocked_agent();
                let view = self.agents_view(plexi_protocol::FleetFilter::All);
                let row = pane_id.and_then(|id| {
                    view.tasks
                        .iter()
                        .flat_map(|t| &t.rows)
                        .find(|r| r.pane_id == id)
                });
                write_json_response(
                    response_file,
                    serde_json::json!({
                        "pane_id": pane_id,
                        "role": row.map(|r| r.role.as_str()),
                        "harness": row.map(|r| r.harness.as_str()),
                        "task_title": row.map(|r| r.task_title.as_str()),
                        "state": row.map(|r| r.display_state.label()),
                    }),
                );
            }
            plexi_protocol::HostRequest::AgentFleet {
                filter,
                response_file,
            } => {
                log::info!("agents: fleet query filter={filter:?}");
                write_json_response(response_file, serde_json::json!(self.agents_view(*filter)));
            }
            plexi_protocol::HostRequest::AgentFleetDismiss {
                target,
                all_failed,
                response_file,
            } => {
                let dismissed = self.dismiss_fleet_agent(*target, *all_failed);
                write_json_response(
                    response_file,
                    serde_json::json!({
                        "ok": !dismissed.is_empty() || *all_failed,
                        "dismissed": dismissed,
                    }),
                );
            }
            plexi_protocol::HostRequest::AgentAsk {
                pane_id,
                question,
                response_file,
            } => {
                if let Some(error) = self.foreign_report(&origin, *pane_id) {
                    self.refuse_cross_pane("agent_ask", &error, *pane_id, response_file);
                    return;
                }
                // The launch record and foreground detector are the host's
                // sources of agent identity for this gate.
                if !self.terminal_incarnation(*pane_id).is_some_and(|t| {
                    !t.exited && (t.agent_launch.is_some() || t.observed_agent.is_some())
                }) {
                    log::info!("pane_ipc: kind=agent_ask refused pane_id={pane_id} reason=agent_terminal_required");
                    write_json_response(
                        response_file,
                        serde_json::json!({
                            "ok": false,
                            "error": "agent ask requires an agent terminal. Start one with `plexi pane new --agent [<entry>]` and run `plexi agent ask` there.",
                        }),
                    );
                    return;
                }
                log::info!(
                    "pane_ipc: kind=agent_ask pane_id={pane_id} question_len={}",
                    question.len()
                );
                let mut found = false;
                let mut parent_pane_id = None;
                let mut agent_label = "agent".to_string();
                let mut session_id = None;
                for win in &mut self.windows {
                    if let Some(pane) = win.panes.get_mut(pane_id) {
                        if let Some(t) = pane.as_terminal_mut() {
                            parent_pane_id = t.parent_pane_id;
                            t.last_blocked_reason =
                                Some(plexi_protocol::AgentBlockedReason::Unknown);
                            if let Some(ref r) = t.agent_role {
                                agent_label = r.clone();
                            } else if let Some(ref h) = t.agent_harness {
                                agent_label = h.clone();
                            } else if let Some(ref a) = t.agent {
                                agent_label = a.agent.clone();
                            }
                            session_id = t.agent_session_id.clone();
                        }
                        found = pane.set_agent(Some(plexi_protocol::PaneAgentState {
                            pane_id: *pane_id,
                            state: plexi_protocol::AgentState::Blocked,
                            agent: agent_label.clone(),
                            detail: Some(question.clone()),
                            session_id: session_id.clone(),
                        }));
                        break;
                    }
                }
                if found {
                    self.mark_workspace_dirty();
                    self.finish_agent_tool_waits(*pane_id, serde_json::json!({
                        "ok": true, "pane_id": pane_id, "status": "question", "question": question,
                    }));
                    let question_payload = serde_json::json!({
                        "pane_id": pane_id,
                        "parent_pane_id": parent_pane_id,
                        "question": question,
                    })
                    .to_string();
                    let _ = self.write_pane_slot_internal(
                        *pane_id,
                        "question",
                        question_payload.as_bytes(),
                        false,
                        true,
                    );
                    let provenance = Provenance {
                        source: Source::Hook,
                        agent_label: agent_label.clone(),
                        session_id: session_id.clone(),
                        raw_event: Some("AgentAsk".to_string()),
                    };
                    self.emit_pane_lifecycle(
                        *pane_id,
                        PaneLifecycleEvent::AgentBlocked {
                            provenance,
                            reason: plexi_protocol::AgentBlockedReason::Unknown,
                        },
                    );
                    self.refresh_portal_context_states();
                    // Tier 1 escalation: a parent agent is woken via
                    // `PaneLifecycleEvent::AgentBlocked` (and the `question` slot) without
                    // interrupting the human. A pane started from a plain shell has a parent
                    // pane but no one there to answer, so the person is asked (stint 1890).
                    let asks_agent = self.asks_parent_agent(*pane_id);
                    log::info!(
                        "agent_ask: pane_id={pane_id} parent={parent_pane_id:?} asked={}",
                        if asks_agent { "parent_agent" } else { "person" }
                    );
                    if let Some(parent) = parent_pane_id.filter(|_| asks_agent) {
                        self.deliver_question_to_parent(*pane_id, parent, &agent_label, question);
                    }
                    let filed = if !asks_agent {
                        self.file_pane_needs_you(
                            *pane_id,
                            crate::broker::gate::NeedsYouKind::Question,
                            question.clone(),
                            session_id,
                            true,
                        )
                        .map(drop)
                    } else {
                        Ok(())
                    };
                    let payload = match filed {
                        Ok(()) => serde_json::json!({
                            "ok": true,
                            "pane_id": pane_id,
                            "parent_pane_id": parent_pane_id,
                            "state": "blocked",
                            "question": question,
                        }),
                        // The question never reached the person: say so.
                        Err(error) => serde_json::json!({
                            "ok": false,
                            "pane_id": pane_id,
                            "error": format!("the question was not filed for the person: {error}"),
                        }),
                    };
                    write_json_response(response_file, payload);
                } else {
                    let payload = serde_json::json!({
                        "ok": false,
                        "error": format!("pane {pane_id} not found or not a terminal"),
                    });
                    write_json_response(response_file, payload);
                }
            }
            plexi_protocol::HostRequest::AgentOpen {
                name,
                cwd,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=agent_open name={name} cwd={cwd} caller={}",
                    origin.class()
                );
                let payload =
                    match self.open_named_agent(name, std::path::Path::new(cwd), None, &origin) {
                        Ok(outcome) => outcome.to_json(),
                        Err(error) => {
                            serde_json::json!({ "ok": false, "error": error })
                        }
                    };
                write_json_response(response_file, payload);
            }
            plexi_protocol::HostRequest::AgentNewChat {
                name,
                cwd,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=agent_new_chat name={name} cwd={cwd} caller={}",
                    origin.class()
                );
                let payload =
                    match self.new_named_agent_chat(name, std::path::Path::new(cwd), None, &origin)
                    {
                        Ok(outcome) => outcome.to_json(),
                        Err(error) => serde_json::json!({ "ok": false, "error": error }),
                    };
                write_json_response(response_file, payload);
            }
            plexi_protocol::HostRequest::AgentReopen {
                query,
                subcontext,
                response_file,
            } => {
                if let Err(error) = crate::app::agent_open::admit_agent_mesh_route("AgentReopen") {
                    write_json_response(
                        response_file,
                        serde_json::json!({ "ok": false, "error": error }),
                    );
                    return;
                }
                log::info!("pane_ipc: kind=agent_reopen query={query} subcontext={subcontext:?}");
                let history = crate::workspace::load_agent_history();
                let matched = history.into_iter().rev().find(|r| {
                    r.run_id == *query || r.session_id.as_deref() == Some(query.as_str())
                });
                let Some(record) = matched else {
                    write_json_response(
                        response_file,
                        serde_json::json!({
                            "ok": false,
                            "error_code": "run_not_found",
                            "error": format!("no closed agent run or session matching '{query}' in agent_history.jsonl"),
                        }),
                    );
                    return;
                };
                let payload = match self.resolve_launch_source(&origin, None) {
                    Ok(caller) => self.reopen_agent_record(&record, subcontext.as_deref(), caller),
                    Err(error) => serde_json::json!({ "ok": false, "error": error }),
                };
                write_json_response(response_file, payload);
            }
            _ => log::error!("pane_ipc: handle_agent_request: misrouted request, dropping"),
        }
    }

    /// Run one `AgentSpawn` request and return its JSON reply. Shared by the IPC
    /// arm and `agent open` (stint 1396), so a started named agent is launched
    /// exactly as `plexi agent start` launches it.
    pub(crate) fn agent_spawn_reply(
        &mut self,
        origin: &crate::broker::caller::RequestOrigin,
        request: &plexi_protocol::HostRequest,
    ) -> serde_json::Value {
        match crate::app::agent_open::admit_agent_mesh_route("AgentSpawn") {
            Ok(admitted) => self.agent_spawn_reply_admitted(origin, None, request, admitted, None),
            Err(error) => serde_json::json!({ "ok": false, "error": error }),
        }
    }

    /// Continue a spawn owned by an already admitted request. Consuming the
    /// proof avoids a second config read and trace during `AgentOpen`.
    /// `host_pane` is the pane host code opens the worker beside (the
    /// palette's focused pane); it is honored only for host origins and is
    /// never a parent or a grant (`resolve_launch_source`).
    pub(crate) fn agent_spawn_reply_admitted(
        &mut self,
        origin: &crate::broker::caller::RequestOrigin,
        host_pane: Option<plexi_host_model::model::PaneId>,
        request: &plexi_protocol::HostRequest,
        _admitted: crate::app::agent_open::AdmittedAgentMeshRoute,
        prepared: Option<&crate::pane_ops::create::ConfiguredAgentLaunch>,
    ) -> serde_json::Value {
        let plexi_protocol::HostRequest::AgentSpawn {
            role,
            harness,
            command,
            task,
            subcontext,
            ephemeral,
            name,
            anchor_pane,
            cwd,
            worktree: _,
            result_schema,
            initial_slots,
            focus,
            response_file: _,
        } = request
        else {
            return serde_json::json!({ "ok": false, "error": "agent_spawn_reply: not an agent_spawn request" });
        };
        let crate::app::launch_plan::LaunchCaller {
            caller_pane: effective_parent,
            anchor_pane: host_anchor,
            source,
            spawned_by,
        } = match self.resolve_launch_source(origin, host_pane) {
            Ok(resolved) => resolved,
            Err(error) => {
                log::warn!("pane_ipc: agent_spawn refused: {error}");
                return serde_json::json!({ "ok": false, "error": error });
            }
        };
        // A worker under a parent reads as that parent's, as its grant does.
        let spawned_by = match effective_parent {
            Some(parent) => self.derive_spawned_by_for_parent(Some(parent)),
            None => spawned_by,
        };
        log::info!(
            "pane_ipc: kind=agent_spawn role={role} harness={harness} subcontext={subcontext:?} ephemeral={ephemeral:?} parent_pane_id={effective_parent:?} spawned_by={spawned_by}"
        );
        if let Err(error) = self.authorize_agent_anchor(origin, *anchor_pane) {
            log::info!("pane_ipc: agent_spawn anchor={anchor_pane:?} refused: {error}");
            return serde_json::json!({ "ok": false, "error_code": "permission_denied", "error": error });
        }
        use crate::pane_ops::create::WorkerCommand;
        let command = match (command.is_empty(), harness.is_empty()) {
            (true, true) => WorkerCommand::Configured {
                ephemeral: *ephemeral,
                admitted: prepared,
            },
            (false, false) => WorkerCommand::Raw {
                harness,
                command,
                ephemeral: ephemeral.unwrap_or(false),
                result_schema: result_schema.clone(),
            },
            _ => {
                return serde_json::json!({ "ok": false, "error": "raw agent spawn requires both harness and command" });
            }
        };
        // Experiment gate (stint 2126): only where a worker spawned from a
        // pane lands. With `agent_children` on it is a background tab of the
        // pane's own tile (stint 2199); `--subcontext`, `agent start` and
        // parentless spawns are never children.
        let child_parent = effective_parent.filter(|_| subcontext.is_none() && !*focus);
        let children = child_parent.is_some()
            && crate::release::feature_enabled(crate::release::ReleaseFeature::AgentChildren);
        let result = self.spawn_agent_worker_attributed(
            crate::pane_ops::create::WorkerAttribution {
                spawned_by: Some(spawned_by.clone()),
                anchor_pane: anchor_pane.or(host_anchor),
                source: Some(source),
            },
            crate::pane_ops::create::WorkerSpawn {
                role,
                command,
                task: task.as_deref().unwrap_or_default(),
                subcontext: subcontext.as_deref(),
                from_pane_id: effective_parent,
                cwd_override: cwd.as_deref().map(std::path::PathBuf::from),
                run_token: None,
                as_tab: children,
                origin_context_id: None,
            },
        );
        let payload = match result {
            Ok(worker) => {
                let new_pane_id = worker.pane_id;
                let target_ctx_id = worker.context_id;
                if let Some(parent) = child_parent {
                    log::info!(
                        "agent_children: placed parent={parent} child={new_pane_id} context={target_ctx_id} flag={}",
                        if children { "on" } else { "off" }
                    );
                }
                self.record_pane_provenance(new_pane_id);
                if *focus {
                    self.focus_started_agent_pane(new_pane_id, effective_parent.or(host_anchor));
                }
                if let Some(ref custom_name) = name {
                    if !custom_name.is_empty() {
                        self.apply_inline_pane_name(new_pane_id, custom_name);
                    }
                }
                if crate::release::feature_enabled(crate::release::ReleaseFeature::FollowWork) {
                    if let Some((_, label)) = initial_slots.iter().find(|(k, _)| k == "work_ref") {
                        if let Some(t) = self
                            .windows
                            .iter_mut()
                            .find_map(|w| w.panes.get_mut(&new_pane_id))
                            .and_then(|p| p.as_terminal_mut())
                        {
                            t.work_ref = super::super::agent_tree::reference(label);
                        }
                    }
                }
                for (slot_key, slot_val) in initial_slots {
                    let _ = self.write_pane_slot_internal(
                        new_pane_id,
                        slot_key,
                        slot_val.as_bytes(),
                        false,
                        true,
                    );
                }
                let portal_pane_id =
                    self.windows
                        .iter()
                        .flat_map(|w| w.panes.values())
                        .find_map(|p| match p {
                            crate::host::pane::Pane::Portal(portal)
                                if portal.target_context_id == target_ctx_id =>
                            {
                                Some(portal.pane_id)
                            }
                            _ => None,
                        });
                serde_json::json!({
                    "ok": true,
                    "pane_id": new_pane_id,
                    "context_id": target_ctx_id,
                    "context_name": self.context_name_for(target_ctx_id),
                    "portal_pane_id": portal_pane_id,
                    "parent_pane_id": effective_parent,
                    "spawned_by": spawned_by,
                    "role": role,
                    "harness": worker.harness,
                    "command": worker.command,
                })
            }
            Err(e) => serde_json::json!({ "ok": false, "error": e }),
        };
        payload
    }

    /// Resume one closed agent run from its history record in a new pane, with
    /// the harness resume command, and return the JSON reply. Shared by
    /// `plexi agent reopen` and `agent open` (stint 1396).
    /// A reopen is a new admission under the authenticated `caller`, narrowed
    /// by the restrictions the record kept (stint 1632): a record kept from a
    /// sealed pane reopens sealed, whoever asks. The record's own parent is
    /// history, never authority: with no authenticated caller pane the run
    /// opens beside its anchor, or else the focused pane, with no parent.
    pub(crate) fn reopen_agent_record(
        &mut self,
        record: &crate::workspace::AgentHistoryRecord,
        subcontext: Option<&str>,
        caller: crate::app::launch_plan::LaunchCaller,
    ) -> serde_json::Value {
        let adapter = crate::cli::agent::harness_adapter(&record.harness);
        let definition_source = crate::agent::source::DefinitionSource::recorded(
            record.definition_source.as_ref(),
            record.claude_memory.as_ref(),
        );
        let session_id = record
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|sid| !sid.is_empty());
        let resume_cmd = match (adapter, session_id) {
            (Some(adapter), _) => crate::cli::agent::RecordedAgent {
                role: record.config_name.as_deref(),
                harness: adapter.harness,
                source: definition_source.clone(),
                ephemeral: record.ephemeral,
                cwd: Some(&record.cwd),
            }
            .reopen(session_id, &crate::config::config_dir()),
            (None, Some(sid)) => crate::cli::agent::ResumeCommand::plain(format!(
                "{} --resume {sid}",
                record.harness
            )),
            (None, None) => crate::cli::agent::ResumeCommand::plain(record.harness.clone()),
        };
        let role = record
            .config_name
            .clone()
            .or_else(|| record.pane_name.clone())
            .unwrap_or_else(|| record.harness.clone());
        // The reopened run's grant is today's role under the authenticated
        // caller, narrowed by the one the record kept: a reopen never runs
        // wider than the run it resumes (stint 1632).
        let recorded = crate::broker::pane_authority::PaneAuthority::recorded(
            record.authority.as_ref(),
            record.permission_posture.as_ref(),
            record.pane_id,
        );
        let result = self
            .resolve_anchored_spawn_location(
                subcontext.map(crate::pane_ops::create::SubcontextTarget::Named),
                caller.caller_pane,
                caller.anchor_pane,
                None,
                Some(record.cwd.clone()),
            )
            .and_then(|placement| {
                let role_grant = match record.config_name.as_deref() {
                    Some(name) => self.admit_defined_worker_role(name, &placement.effective_cwd)?,
                    None => None,
                };
                let resume_cmd = crate::cli::agent::bind_saved_claude_memory(
                    resume_cmd,
                    record.claude_memory.as_ref(),
                    &record.harness,
                    record.config_name.as_deref(),
                    record.ephemeral,
                )?;
                let launch_command = crate::cli::agent::with_resume_hooks(
                    crate::cli::AgentHarness::parse(&record.harness),
                    &resume_cmd,
                    session_id,
                    record.claude_memory.is_some(),
                );
                self.launch_agent_worker(
                    crate::pane_ops::create::AgentWorkerLaunch {
                        grant: crate::pane_ops::create::AgentWorkerGrant {
                            source: caller.source,
                            role: role_grant,
                            recorded,
                        },
                        pane_id: None,
                        spawned_by: Some(caller.spawned_by),
                        role: &role,
                        agent_role: record.config_name.as_deref(),
                        harness: &record.harness,
                        command: &launch_command,
                        claude_memory: record.claude_memory.clone(),
                        definition_source,
                        task: record.summary.as_deref().unwrap_or_default(),
                        ephemeral: false,
                        result_schema: None,
                        run_token: None,
                    },
                    placement,
                )
                .map(|(pane_id, context_id)| (pane_id, context_id, resume_cmd))
            });
        let payload = match result {
            Ok((new_pane_id, target_ctx_id, resume_cmd)) => {
                for win in &mut self.windows {
                    if let Some(pane) = win.panes.get_mut(&new_pane_id) {
                        if let Some(t) = pane.as_terminal_mut() {
                            t.agent_session_id = record.session_id.clone();
                            t.last_resumed_command = Some(resume_cmd.shown.clone());
                            t.slots = record.slots.clone();
                            if let Some(ref mut a) = t.agent {
                                a.session_id = record.session_id.clone();
                                a.state = plexi_protocol::AgentState::Idle;
                            }
                        }
                        break;
                    }
                }
                self.mark_workspace_dirty();
                log::info!(
                    "agent_reopen: reopened run_id={} session_id={:?} harness={} in pane {new_pane_id}",
                    record.run_id,
                    record.session_id,
                    record.harness
                );
                serde_json::json!({
                    "ok": true,
                    "pane_id": new_pane_id,
                    "context_id": target_ctx_id,
                    "run_id": record.run_id,
                    "session_id": record.session_id,
                    "harness": record.harness,
                    "role": role,
                    "command": resume_cmd.shown,
                    "cwd": record.cwd,
                })
            }
            Err(e) => serde_json::json!({
                "ok": false,
                "error": e,
            }),
        };
        payload
    }

    /// Commit `pane_id`'s completion: validate and store the result, publish
    /// it to waiters and the parent, and return the reply payload. Shared by
    /// `agent done` and handoff, which publishes the successor first.
    pub(crate) fn complete_agent_pane(
        &mut self,
        pane_id: u64,
        result: Option<&str>,
        summary: Option<&str>,
    ) -> serde_json::Value {
        let pane_id = &pane_id;
        let raw_result = result.unwrap_or("{}");
        let summary_str = summary.unwrap_or_default();
        log::info!(
            "pane_ipc: kind=agent_done pane_id={pane_id} result_len={} summary_len={}",
            raw_result.len(),
            summary_str.len()
        );
        let pane_alive = self.find_pane_in_any_window(*pane_id).is_some();
        if !pane_alive && !self.pane_results.contains_key(pane_id) {
            return serde_json::json!({
                "ok": false,
                "pane_id": pane_id,
                "error_code": "pane_not_found",
                "error": format!("pane {pane_id} not found"),
            });
        }
        match self
            .pane_results
            .entry(*pane_id)
            .or_default()
            .write_payload(raw_result)
        {
            Ok((turn, committed)) => {
                log::info!("pane_result: agent done committed pane_id={pane_id} turn={turn}");
                self.complete_result_waits(*pane_id);
                self.finish_agent_tool_waits(
                    *pane_id,
                    serde_json::json!({
                        "ok": true, "pane_id": pane_id, "status": "completed",
                        "summary": summary_str, "result": committed,
                    }),
                );
                let completed_payload = serde_json::json!({
                    "pane_id": pane_id,
                    "status": "completed",
                    "summary": summary_str,
                    "result": committed,
                })
                .to_string();
                if !summary_str.is_empty() {
                    let _ = self.write_pane_slot_internal(
                        *pane_id,
                        "summary",
                        summary_str.as_bytes(),
                        false,
                        true,
                    );
                }
                let slot_res = self.write_pane_slot_internal(
                    *pane_id,
                    "completed",
                    completed_payload.as_bytes(),
                    false,
                    true,
                );
                let mut agent_label = "agent".to_string();
                let mut agent_harness = None;
                let mut session_id = None;
                let mut parent_pane_id = None;
                let mut workspace_roots = Vec::new();
                let mut pane_ctx_id = None;
                for win in &mut self.windows {
                    if let Some(pane) = win.panes.get_mut(pane_id) {
                        pane_ctx_id = Some(win.context_id);
                        // The worker's terminal, under any overlay covering it
                        // (stint 1673).
                        if let Some(t) = pane.terminal_incarnation_mut() {
                            parent_pane_id = t.parent_pane_id;
                            t.agent_completed = true;
                            t.fleet_result = Some(committed.clone());
                            t.fleet_done_unseen = true;
                            t.fleet_seen = false;
                            t.fleet_since = crate::platform::clock::now_secs();
                            t.last_blocked_reason = None;
                            agent_harness = t.agent_harness.clone();
                            if let Some(ref r) = t.agent_role {
                                agent_label = r.clone();
                            } else if let Some(ref h) = t.agent_harness {
                                agent_label = h.clone();
                            } else if let Some(ref a) = t.agent {
                                agent_label = a.agent.clone();
                            } else if let Some(ref n) = t.name {
                                if !n.trim().is_empty() && n != "terminal" {
                                    agent_label = n.clone();
                                }
                            }
                            if let Some(ref cwd) = t.initial_cwd {
                                if let Some(ws) =
                                    crate::app::registry::resolve_agent_lookup_workspace_root(cwd)
                                {
                                    workspace_roots.push(ws);
                                }
                                if !workspace_roots.contains(cwd) {
                                    workspace_roots.push(cwd.clone());
                                }
                            }
                            session_id = t.agent_session_id.clone();
                        }
                        if !workspace_roots.contains(&win.path) {
                            workspace_roots.push(win.path.clone());
                        }
                        let done_state = if agent_harness.as_deref() == Some("script") {
                            plexi_protocol::AgentState::Completed
                        } else {
                            plexi_protocol::AgentState::Idle
                        };
                        let _ = pane.set_agent(Some(plexi_protocol::PaneAgentState {
                            pane_id: *pane_id,
                            state: done_state,
                            agent: agent_label.clone(),
                            detail: (!summary_str.is_empty()).then(|| summary_str.to_string()),
                            session_id: session_id.clone(),
                        }));
                        break;
                    }
                }
                if let Some(cid) = pane_ctx_id {
                    if let Some(ctx) = self.router.iter().find(|c| c.context_id == cid) {
                        if !workspace_roots.contains(&ctx.root) {
                            workspace_roots.insert(0, ctx.root.clone());
                        }
                    }
                }
                if workspace_roots.is_empty() {
                    workspace_roots.push(self.router.active().root.clone());
                }
                let outcome = crate::workspace::QueuedChildResult {
                    child_pane_id: *pane_id,
                    child_agent: agent_label.clone(),
                    status: "completed".to_string(),
                    summary: (!summary_str.is_empty()).then(|| summary_str.to_string()),
                    result_json: committed.to_string(),
                    finished_at_epoch_secs: crate::platform::clock::now_secs(),
                };
                let has_content = outcome.display_content().is_some();
                let profile_dir = crate::config::config_dir();
                let persisted = has_content.then(|| {
                    crate::cli::agent::persist_agent_done_result(
                        *pane_id,
                        &agent_label,
                        agent_harness.as_deref(),
                        session_id.as_deref(),
                        summary_str,
                        &committed,
                        &workspace_roots,
                        &profile_dir,
                    )
                });
                let (result_md_path, result_json_path) = match persisted {
                    None => {
                        log::info!(
                            "agent_done: pane_id={pane_id} completed without display content"
                        );
                        (None, None)
                    }
                    Some(Ok((md_p, js_p, _, _))) => (
                        Some(md_p.to_string_lossy().into_owned()),
                        Some(js_p.to_string_lossy().into_owned()),
                    ),
                    Some(Err(e)) => {
                        log::warn!("agent_done: failed to persist result for pane {pane_id}: {e}");
                        (None, None)
                    }
                };
                self.withdraw_agent_attention_items(
                    *pane_id,
                    crate::broker::gate::AgentQuestionEnd::AgentDone,
                );
                if has_content && !self.pane_has_parent_agent(*pane_id) {
                    let done_title = if summary_str.trim().is_empty() {
                        format!("{agent_label} done")
                    } else {
                        format!("{agent_label} done: {}", summary_str.trim())
                    };
                    let resource = result_md_path
                        .clone()
                        .unwrap_or_else(|| format!("pane:{pane_id}"));
                    if let Err(e) =
                        crate::broker::gate::PermissionMonitor::for_profile(&profile_dir)
                            .map_err(|error| error.to_string())
                            .and_then(|monitor| {
                                let owner = self
                                    .pane_principal(*pane_id)
                                    .ok_or("pane has no live authority")?;
                                monitor.file_needs_you_with_details(
                                    crate::broker::gate::NeedsYouFile {
                                        kind: crate::broker::gate::NeedsYouKind::AgentDone,
                                        actor: crate::broker::principal::RecordOwner::Pane(owner),
                                        resource,
                                        summary: done_title,
                                        expires_at: None,
                                        run_tag: session_id
                                            .clone()
                                            .or_else(|| Some(format!("pane:{pane_id}"))),
                                    },
                                    Some(crate::broker::gate::NeedsYouDetails {
                                        pane_id: Some(*pane_id),
                                        session_id: session_id.clone(),
                                        preview_refs: result_md_path.clone().into_iter().collect(),
                                        ..Default::default()
                                    }),
                                )
                            })
                    {
                        log::warn!(
                            "agent_done: could not file attention item for pane {pane_id}: {e}"
                        );
                    }
                }
                if self.fleet_focused_pane() == Some(*pane_id) {
                    self.mark_agent_seen(*pane_id);
                }
                self.mark_workspace_dirty();
                let provenance = Provenance {
                    source: Source::LegacyReport,
                    agent_label,
                    session_id,
                    raw_event: Some("AgentDone".to_string()),
                };
                self.emit_pane_lifecycle(
                    *pane_id,
                    PaneLifecycleEvent::TurnFinished {
                        provenance: provenance.clone(),
                    },
                );
                self.emit_pane_lifecycle(*pane_id, PaneLifecycleEvent::AgentIdle { provenance });
                self.record_child_agent_result(parent_pane_id, outcome);
                self.report_agent_attention(
                    *pane_id,
                    &plexi_protocol::AgentState::Completed,
                    (!summary_str.is_empty()).then_some(summary_str),
                );
                self.flush_pending_child_results_if_idle(*pane_id);
                self.refresh_portal_context_states();
                let payload = match slot_res {
                    Ok((path, bytes)) => serde_json::json!({
                        "ok": true,
                        "pane_id": pane_id,
                        "slot": "completed",
                        "path": path.to_string_lossy(),
                        "result_path": result_md_path,
                        "json_path": result_json_path,
                        "bytes": bytes,
                        "result": committed,
                        "summary": summary,
                    }),
                    Err(e) => serde_json::json!({
                        "ok": true,
                        "pane_id": pane_id,
                        "result_path": result_md_path,
                        "json_path": result_json_path,
                        "result": committed,
                        "summary": summary,
                        "slot_warning": e,
                    }),
                };
                payload
            }
            Err(err) => {
                log::warn!(
                    "pane_ipc: agent_done validation failed for pane {pane_id}: {}",
                    err.message()
                );
                serde_json::json!({
                    "ok": false,
                    "pane_id": pane_id,
                    "error_code": err.error_code(),
                    "error": err.message(),
                    "validation_errors": err.validation_errors(),
                })
            }
        }
    }

    /// After a completion: close an ephemeral `agent call` child.
    pub(crate) fn close_completed_ephemeral_child(&mut self, pane_id: u64) {
        let close = self.agent_tool_children.contains_key(&pane_id)
            && self
                .windows
                .iter()
                .find_map(|w| w.panes.get(&pane_id))
                .and_then(|p| p.as_terminal())
                .is_some_and(|t| t.ephemeral);
        if close {
            self.close_pane_by_id(pane_id);
        }
    }
}
