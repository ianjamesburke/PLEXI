//! Agent state reports and notifications.

use crate::app::PendingNotification;
use crate::app::PlexiApp;
use crate::host::pane_lifecycle::PaneLifecycleEvent;
use crate::host::pane_lifecycle::Provenance;
use crate::host::pane_lifecycle::Source;
use crate::rpc::write_json_response;
use crate::rpc::write_response;

impl PlexiApp {
    pub(super) fn handle_status_request(
        &mut self,
        origin: crate::broker::caller::RequestOrigin,
        cmd: &plexi_protocol::HostRequest,
    ) {
        match cmd {
            plexi_protocol::HostRequest::SetAgentState {
                pane_id,
                state,
                agent,
                detail,
                session_id,
                event,
                blocked_reason,
                hook,
            } => {
                if let Some(error) = self.foreign_report(&origin, *pane_id) {
                    log::info!("pane_ipc: kind=set_agent_state refused: {error}");
                    return;
                }
                let harness_exit = event.as_deref() == Some("HarnessExit");
                let agent_exited =
                    harness_exit || *state == plexi_protocol::AgentState::ExitedUnreported;
                if agent_exited {
                    self.withdraw_exited_agent_attention(*pane_id);
                }
                if hook.as_ref().is_some_and(|hook| hook.legacy_report)
                    && !self.stale_agent_hook_warned
                {
                    self.stale_agent_hook_warned = true;
                    let script = crate::cli::agent::agent_state_script_path();
                    log::warn!(
                        "agent_hook: stale script {} sent a legacy report without the hook payload",
                        script.display()
                    );
                }
                let already_completed = self
                    .pane_results
                    .get(pane_id)
                    .is_some_and(|r| r.committed.is_some())
                    || self
                        .windows
                        .iter()
                        .find_map(|w| w.panes.get(pane_id))
                        .and_then(|p| p.as_terminal())
                        .is_some_and(|t| t.agent_completed || t.slots.contains_key("completed"));
                if agent_exited && already_completed {
                    log::info!(
                        "pane_ipc: kind=set_agent_state pane_id={pane_id} agent={agent} state=Completed (harness_exit_after_done)"
                    );
                    let mut ephemeral = false;
                    for win in &mut self.windows {
                        if let Some(pane) = win.panes.get_mut(pane_id) {
                            let existing_agent = pane.agent().cloned();
                            if let Some(t) = pane.as_terminal_mut() {
                                ephemeral = t.ephemeral;
                                t.agent_completed = true;
                            }
                            if let Some(mut a) = existing_agent {
                                a.state = plexi_protocol::AgentState::Completed;
                                let _ = pane.set_agent(Some(a));
                                self.attention_queue
                                    .dismissed_ids
                                    .remove(&format!("agent-failed-{pane_id}"));
                            }
                            break;
                        }
                    }
                    if self.fleet_focused_pane() == Some(*pane_id)
                        || self.pulled_child_results.contains(pane_id)
                    {
                        self.mark_agent_seen(*pane_id);
                    }
                    self.refresh_portal_context_states();
                    self.mark_workspace_dirty();
                    if ephemeral {
                        self.close_pane_by_id(*pane_id);
                    }
                    return;
                }
                log::info!(
                    "pane_ipc: kind=set_agent_state pane_id={pane_id} agent={agent} state={state:?} detail_present={}",
                    detail.is_some()
                );
                if harness_exit {
                    let has_terminal = self.terminal_incarnation(*pane_id).is_some();
                    let (tail, parent_pane_id, child_agent) = self
                        .windows
                        .iter()
                        .find_map(|w| w.panes.get(pane_id))
                        .and_then(|p| p.terminal_incarnation())
                        .map(|t| {
                            let label = t
                                .agent_role
                                .clone()
                                .or_else(|| t.agent_harness.clone())
                                .or_else(|| t.agent.as_ref().map(|a| a.agent.clone()))
                                .unwrap_or_else(|| agent.clone());
                            (t.capture_tail_preview(), t.parent_pane_id, label)
                        })
                        .unwrap_or_else(|| (None, None, agent.clone()));
                    if *state == plexi_protocol::AgentState::ExitedUnreported {
                        let final_output = tail.unwrap_or_default();
                        let result_state = self.pane_results.entry(*pane_id).or_default();
                        let fallback = if let Some(schema) = result_state.schema.as_ref() {
                            let candidate = serde_json::json!({"unvalidated_text": final_output});
                            let schema_error = crate::host::pane_result::validate_instance(schema, &candidate)
                                .err()
                                .map(|errors| errors.join("; "))
                                .unwrap_or_else(|| "final output was not submitted through agent done and is unvalidated".into());
                            serde_json::json!({
                                "unvalidated": true,
                                "source": "final_output",
                                "unvalidated_text": final_output,
                                "schema_error": schema_error,
                            })
                        } else {
                            serde_json::json!({
                                "unvalidated": true,
                                "source": "final_output",
                                "text": final_output,
                            })
                        };
                        // A clean harness exit has no second turn to repair a schema mismatch.
                        // Its final text is kept as diagnostics and never becomes the result.
                        // A repeat of the same exit refreshes it; only the parent is
                        // told once. A relaunch clears it, so a second exit is new.
                        // With no terminal left to read, the saved output stands.
                        let saved = result_state.unvalidated.take();
                        let repeat = saved.is_some();
                        let fallback = match saved {
                            Some(saved) if !has_terminal => saved,
                            _ => fallback,
                        };
                        result_state.unvalidated = Some(fallback.clone());
                        log::info!(
                            "pane_result: pane_id={pane_id} harness exited without a result; final output kept as unvalidated repeat={repeat}"
                        );
                        self.finish_agent_tool_waits(
                            *pane_id,
                            serde_json::json!({
                                "ok": false, "pane_id": pane_id, "status": "exited_unreported",
                                "error_code": "exited_unreported",
                                "error": format!(
                                    "the agent in pane {pane_id} exited without agent done"
                                ),
                                "result": null,
                                "unvalidated_output": fallback,
                            }),
                        );
                        self.mark_agent_exited_unreported(
                            *pane_id,
                            detail
                                .as_deref()
                                .unwrap_or("harness exited without agent done"),
                        );
                        self.fail_result_waits_without_result(*pane_id);
                        if repeat {
                            return;
                        }
                        self.record_child_agent_result(
                            parent_pane_id,
                            crate::workspace::QueuedChildResult {
                                child_pane_id: *pane_id,
                                child_agent,
                                status: "exited_unreported".to_string(),
                                summary: Some(
                                    detail
                                        .as_deref()
                                        .unwrap_or("harness exited without agent done")
                                        .to_string(),
                                ),
                                result_json: serde_json::to_string(&fallback)
                                    .unwrap_or_else(|_| "{}".to_string()),
                                finished_at_epoch_secs: crate::platform::clock::now_secs(),
                            },
                        );
                        return;
                    }
                    // A failure is its own outcome; an earlier exit's output is not its.
                    if let Some(state) = self.pane_results.get_mut(pane_id) {
                        state.unvalidated = None;
                    }
                    let reason = format!(
                        "{}{}",
                        detail
                            .as_deref()
                            .unwrap_or("harness exited without agent done"),
                        tail.map(|tail| format!("\n{tail}")).unwrap_or_default()
                    );
                    self.mark_agent_failed(*pane_id, &reason);
                    self.record_child_agent_result(
                        parent_pane_id,
                        crate::workspace::QueuedChildResult {
                            child_pane_id: *pane_id,
                            child_agent,
                            status: "failed".to_string(),
                            summary: Some(reason.clone()),
                            result_json: serde_json::json!({ "error": reason }).to_string(),
                            finished_at_epoch_secs: crate::platform::clock::now_secs(),
                        },
                    );
                    return;
                }
                if !agent_exited
                    && self.hold_report(*pane_id, agent, state, event.as_deref(), hook.as_ref())
                {
                    if event.as_deref() == Some("UserPromptSubmit") {
                        self.begin_agent_turn(
                            *pane_id,
                            crate::app::fleet::TurnSource::Hook("UserPromptSubmit"),
                        );
                        self.withdraw_agent_attention_items(
                            *pane_id,
                            crate::broker::gate::AgentQuestionEnd::TurnStarted,
                        );
                    } else {
                        self.withdraw_agent_attention_items(
                            *pane_id,
                            crate::broker::gate::AgentQuestionEnd::StateReport,
                        );
                    }
                    return;
                }
                let mut found = false;
                let mut dirty = false;
                for win in &mut self.windows {
                    if let Some(pane) = win.panes.get_mut(pane_id) {
                        if let Some(t) = pane.as_terminal_mut() {
                            if let Some(sid) = session_id.as_ref().filter(|s| !s.is_empty()) {
                                if t.agent_session_id.as_ref() != Some(sid) {
                                    t.agent_session_id = Some(sid.clone());
                                    dirty = true;
                                }
                            }
                            if t.agent_harness.is_none() {
                                if let Some(h) = crate::cli::AgentHarness::parse(agent) {
                                    t.agent_harness = Some(h.as_str().to_string());
                                    dirty = true;
                                }
                            }
                            let new_reason = if matches!(
                                state,
                                plexi_protocol::AgentState::Blocked
                                    | plexi_protocol::AgentState::NeedsYou
                            ) {
                                *blocked_reason
                            } else {
                                None
                            };
                            if t.last_blocked_reason != new_reason {
                                t.last_blocked_reason = new_reason;
                                dirty = true;
                            }
                            if *state == plexi_protocol::AgentState::Completed && !t.agent_completed
                            {
                                t.agent_completed = true;
                                dirty = true;
                            }
                        }
                        let effective_agent = pane
                            .as_terminal()
                            .and_then(|t| t.agent_role.clone())
                            .unwrap_or_else(|| agent.clone());
                        let (set_ok, state_dirty) =
                            pane.set_agent_with_dirty(Some(plexi_protocol::PaneAgentState {
                                pane_id: *pane_id,
                                state: state.clone(),
                                agent: effective_agent,
                                detail: detail.clone(),
                                session_id: session_id.clone(),
                            }));
                        found = set_ok;
                        dirty |= state_dirty;
                        break;
                    }
                }
                if self.fleet_focused_pane() == Some(*pane_id)
                    || self.pulled_child_results.contains(pane_id)
                {
                    self.mark_agent_seen(*pane_id);
                }
                if dirty {
                    self.mark_workspace_dirty();
                }
                if found {
                    if !matches!(
                        state,
                        plexi_protocol::AgentState::Failed
                            | plexi_protocol::AgentState::Blocked
                            | plexi_protocol::AgentState::ExitedUnreported
                    ) {
                        self.attention_queue
                            .dismissed_ids
                            .remove(&format!("agent-failed-{pane_id}"));
                    }
                    let provenance = Provenance {
                        source: if event.is_some() {
                            Source::Hook
                        } else {
                            Source::LegacyReport
                        },
                        agent_label: agent.clone(),
                        session_id: session_id.clone(),
                        raw_event: event.clone(),
                    };
                    let fact =
                        PaneLifecycleEvent::from_report(state, provenance.clone(), *blocked_reason);
                    let session_started =
                        matches!(&fact, PaneLifecycleEvent::SessionStarted { .. });
                    let session_ended = matches!(&fact, PaneLifecycleEvent::SessionEnded { .. });
                    if session_started
                        || matches!(
                            state,
                            plexi_protocol::AgentState::Working
                                | plexi_protocol::AgentState::Blocked
                                | plexi_protocol::AgentState::NeedsYou
                        )
                    {
                        self.note_agent_relaunched(*pane_id);
                    }
                    let boot_failed =
                        session_ended || matches!(&fact, PaneLifecycleEvent::TurnFailed { .. });
                    let idle = *state == plexi_protocol::AgentState::Idle
                        && matches!(
                            &fact,
                            PaneLifecycleEvent::TurnFinished { .. }
                                | PaneLifecycleEvent::SessionStarted { .. }
                        );
                    self.emit_pane_lifecycle(*pane_id, fact);
                    if idle {
                        self.emit_pane_lifecycle(
                            *pane_id,
                            PaneLifecycleEvent::AgentIdle {
                                provenance: provenance.clone(),
                            },
                        );
                    }
                    if session_ended {
                        if let Some(tracked) = self.host.pane_lifecycle_mut(*pane_id) {
                            tracked.booted = false;
                        }
                    } else if *state == plexi_protocol::AgentState::Idle
                        && (session_started || event.is_none())
                    {
                        self.emit_agent_booted(*pane_id, provenance);
                    }
                    self.refresh_portal_context_states();
                    log::info!("pane_ipc: set_agent_state: pane_id={pane_id} stored on pane");
                    // 2-tier escalation (stint 0802):
                    // Tier 1 (`AgentState::Blocked`) on a child worker pane whose parent is an agent
                    // wakes the master agent via `PaneLifecycleEvent::AgentBlocked` without
                    // interrupting the human via `PermissionMonitor::file_needs_you`.
                    // Tier 2 (`AgentState::NeedsYou`, or `Blocked` on an unparented root agent)
                    // files a human-owned NeedsYou record.
                    let should_file_human_needs_you = match state {
                        plexi_protocol::AgentState::NeedsYou => true,
                        plexi_protocol::AgentState::Blocked => {
                            !self.asks_parent_agent(*pane_id)
                                && *blocked_reason
                                    != Some(plexi_protocol::AgentBlockedReason::PermissionPrompt)
                        }
                        _ => false,
                    };
                    if should_file_human_needs_you {
                        let summary = detail
                            .clone()
                            .filter(|text| !text.is_empty())
                            .unwrap_or_else(|| format!("{agent} is blocked"));
                        let kind = if *state == plexi_protocol::AgentState::NeedsYou
                            || event.as_deref() == Some("AskQuestion")
                            || event.as_deref() == Some("AgentAsk")
                        {
                            crate::broker::gate::NeedsYouKind::Question
                        } else {
                            crate::broker::gate::NeedsYouKind::BlockedRun
                        };
                        // Fire-and-forget: a failure is traced, with no caller to tell.
                        let filed = self
                            .file_pane_needs_you(*pane_id, kind, summary, session_id.clone(), false)
                            .ok();
                        self.note_prompt_row(*pane_id, event.as_deref(), filed);
                    } else if !agent_exited
                        && !matches!(
                            state,
                            plexi_protocol::AgentState::NeedsYou
                                | plexi_protocol::AgentState::Blocked
                        )
                    {
                        let end = match event.as_deref() {
                            Some(prompt @ ("UserPromptSubmit" | "before_agent_start")) => {
                                self.begin_agent_turn(
                                    *pane_id,
                                    crate::app::fleet::TurnSource::Hook(prompt),
                                );
                                crate::broker::gate::AgentQuestionEnd::TurnStarted
                            }
                            _ => crate::broker::gate::AgentQuestionEnd::StateReport,
                        };
                        self.withdraw_agent_attention_items(*pane_id, end);
                    }
                    // Fast path: answer a parked `pane new --agent` spawn the
                    // frame the hook report lands. The host-observed detector
                    // path is picked up by the level-triggered re-check in
                    // `service_pending_agent_boots` instead.
                    if boot_failed {
                        self.fail_agent_boots_from_terminal_report(*pane_id);
                    } else {
                        self.complete_agent_boots(*pane_id);
                        if *state == plexi_protocol::AgentState::Idle {
                            self.flush_pending_child_results_if_idle(*pane_id);
                        }
                    }
                } else {
                    log::warn!(
                        "pane_ipc: set_agent_state: pane_id={pane_id} not found or not agent-addressable"
                    );
                }
            }
            plexi_protocol::HostRequest::SetPipStatus { pane_id, status } => {
                log::info!("pane_ipc: kind=set_pip_status pane_id={pane_id} status={status:?}");
                let mut found = false;
                for win in &mut self.windows {
                    if let Some(pane) = win.panes.get_mut(pane_id) {
                        found = pane.set_pip_status(Some(*status));
                        break;
                    }
                }
                if found {
                    log::info!("pane_ipc: set_pip_status: pane_id={pane_id} stored on pane");
                } else {
                    log::warn!(
                        "pane_ipc: set_pip_status: pane_id={pane_id} not found or not a view pane"
                    );
                }
            }
            plexi_protocol::HostRequest::GetAgentTree { response_file } => {
                let context_id = origin
                    .socket_caller()
                    .and_then(crate::broker::caller::SocketCaller::pane)
                    .map_or_else(|| self.router.active().context_id, |pane| pane.context_id);
                let tree = self.agent_tree_snapshot(context_id);
                log::info!("agent_tree: context={context_id} ok={}", tree["ok"]);
                write_json_response(response_file, tree);
            }
            plexi_protocol::HostRequest::GetAgentStates { response_file } => {
                log::info!("pane_ipc: kind=get_agent_states response_file={response_file:?}");
                self.refresh_agent_rollups();
                let states: Vec<serde_json::Value> = self
                    .windows
                    .iter()
                    .flat_map(|win| win.panes.values())
                    .filter_map(|pane| {
                        let mut state = serde_json::json!(pane.effective_agent()?);
                        if let Some(rollup) =
                            pane.as_terminal().and_then(|t| t.child_rollup.as_ref())
                        {
                            state["rollup"] = serde_json::json!(rollup);
                        }
                        Some(state)
                    })
                    .collect();
                let json_str = serde_json::to_string(&states).unwrap_or_else(|_| "[]".to_string());
                write_response(response_file, json_str.as_bytes());
            }
            plexi_protocol::HostRequest::Notify {
                notify_id,
                title,
                body,
                kind,
                options,
                input_prompt,
                required,
                image_inline,
                image_pipe_id,
                timeout_secs,
                on_dismiss,
                response_file,
                scope,
                ..
            } => {
                let internal_id = notify_id
                    .clone()
                    .unwrap_or_else(|| format!("__host__:{}", crate::platform::clock::now_nanos()));
                // The sender is the host-classified caller (stint 1285); no
                // wire field names one.
                let resolved = origin
                    .socket_caller()
                    .and_then(crate::broker::caller::SocketCaller::pane)
                    .map(|pane| (pane.visible_pane, pane.context_id, pane.window_id));
                log::info!(
                    "pane_ipc: kind=notify title_chars={} choices={} scope={:?} caller={} sender={resolved:?} response_file={:?}",
                    title.chars().count(),
                    options.len(),
                    scope,
                    origin.class(),
                    response_file
                );
                let (caller_context_id, caller_window_id) = match resolved {
                    Some((_, context_id, window_id)) => (Some(context_id), Some(window_id)),
                    None => (None, None),
                };
                // Unscoped `plexi notify` belongs to the context that produced
                // it; `--scope global` is the opt-in. A context or window
                // scope with no resolvable sender (outside-pane caller, a
                // dead peer pid, or a peer that matches no live terminal
                // pane) escalates to global: showing the notification
                // everywhere is the only resolution that cannot hide it, and
                // attaching it to some other context would fabricate
                // provenance. `caller_context_id` and `caller_window_id` are
                // always both `Some` or both `None` — they come from the
                // same resolved `(pane_id, context_id, window_id)` tuple, so
                // there is no "context resolved but window didn't" case to
                // narrow separately; the pre-fix `source_context_id`-only
                // fallback that produced that case is exactly the forgeable
                // input this stint removes.
                // An explicit context or window scope the host cannot resolve
                // is refused, never widened: the sender limited its audience
                // (Codex 3290 r3). Only an unscoped notify falls back below.
                let explicit_unresolvable = match scope {
                    Some(plexi_protocol::NotifyScope::Context) => caller_context_id.is_none(),
                    Some(plexi_protocol::NotifyScope::Window) => caller_window_id.is_none(),
                    _ => false,
                };
                if explicit_unresolvable {
                    log::info!(
                        "pane_ipc: notify refused: explicit scope {scope:?} from a {} caller has no context",
                        origin.class()
                    );
                    if let Some(file) = response_file {
                        write_json_response(
                            file,
                            serde_json::json!({
                                "ok": false,
                                "error_code": "scope_unresolvable",
                                "error": "--scope context or window needs a caller in a Plexi pane; use --scope global",
                            }),
                        );
                    }
                    return;
                }
                let effective_scope = match scope.unwrap_or_default() {
                    plexi_protocol::NotifyScope::Global => plexi_protocol::NotifyScope::Global,
                    plexi_protocol::NotifyScope::Context if caller_context_id.is_some() => {
                        plexi_protocol::NotifyScope::Context
                    }
                    plexi_protocol::NotifyScope::Window if caller_window_id.is_some() => {
                        plexi_protocol::NotifyScope::Window
                    }
                    unresolvable => {
                        log::warn!(
                            "pane_ipc: notify: scope {unresolvable:?} needs a pane caller but the caller is {} — \
                             escalating to global so the notification stays reachable",
                            origin.class()
                        );
                        plexi_protocol::NotifyScope::Global
                    }
                };
                // The host-resolved sender pane, so `dismiss_notification_from_sender`
                // can check ownership against a value the requester never
                // controlled instead of re-parsing it out of `notify_id` (the
                // pre-fix behavior — `notify_id` is itself client-generated,
                // so that check was comparing two attacker-controlled values
                // against each other). 0 = no resolvable sender — the
                // notification can never be dismissed via `plexi notify
                // dismiss`, same as before this fix for any non-CLI-format
                // notify_id. Deliberately NOT `sender_pane_id`: that field
                // drives auto-dismiss-on-focus (`notifications.rs`), which
                // CLI notifications opt out of on purpose.
                let dismiss_owner_pane_id = resolved.map(|(pane_id, ..)| pane_id).unwrap_or(0);
                let is_invalid_choice =
                    matches!(kind, plexi_protocol::NotifyKind::Choice) && options.is_empty();
                if is_invalid_choice {
                    log::warn!(
                        "pane_ipc: notify id={internal_id:?} has no choices; resolving explicitly"
                    );
                    self.deliver_notify_action(
                        0,
                        internal_id,
                        "invalid_choice".to_string(),
                        Some(crate::app::notifications::NOTIFY_OUTCOME_INVALID.to_string()),
                        response_file.clone(),
                        None,
                    );
                } else {
                    self.enqueue_notification(
                        crate::app::notifications::NotifySource::Cli,
                        PendingNotification {
                            notify_id: internal_id,
                            dismiss_owner_pane_id,
                            // 0 = no context / no window, the same sentinel
                            // host-internal notifications use. Real ids start at 1.
                            source_context_id: caller_context_id.unwrap_or(0),
                            source_window_id: caller_window_id.unwrap_or(0),
                            scope: effective_scope,
                            title: title.clone(),
                            body: body.clone(),
                            kind: kind.clone(),
                            options: options.clone(),
                            input_prompt: input_prompt.clone(),
                            required: *required,
                            image_inline: image_inline.clone(),
                            image_pipe_id: image_pipe_id.clone(),
                            response_file: response_file.clone(),
                            timeout_secs: *timeout_secs,
                            on_dismiss: on_dismiss.clone(),
                            ..Default::default()
                        },
                    );
                }
            }
            plexi_protocol::HostRequest::DismissNotification {
                notify_id,
                response_file,
            } => {
                // Ownership is the host-classified caller's pane (stint 1285).
                let resolved = origin
                    .socket_caller()
                    .and_then(crate::broker::caller::SocketCaller::pane)
                    .map(|pane| (pane.visible_pane, pane.context_id, pane.window_id));
                log::info!(
                    "pane_ipc: kind=dismiss_notification caller={} sender={resolved:?}",
                    origin.class()
                );
                let result = match resolved {
                    Some((pane_id, _, _)) => self
                        .dismiss_notification_from_sender(notify_id, pane_id)
                        .map(|()| "dismissed"),
                    None => Err("notify dismiss requires a resolvable caller pane"),
                };
                match result {
                    Ok(message) => {
                        write_response(response_file, message.as_bytes());
                    }
                    Err(message) => {
                        log::warn!("pane_ipc: notify dismiss id={notify_id:?}: {message}");
                        write_response(response_file, message.as_bytes());
                    }
                }
            }
            _ => log::error!("pane_ipc: handle_status_request: misrouted request, dropping"),
        }
    }
}
