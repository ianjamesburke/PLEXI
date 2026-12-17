//! Input delivered into a pane: send, keys, drops, clicks, drags.

use crate::app::PlexiApp;
use crate::rpc::write_json_response;
use crate::rpc::write_response;

impl PlexiApp {
    pub(super) fn handle_input_request(
        &mut self,
        origin: crate::broker::caller::RequestOrigin,
        cmd: &plexi_protocol::HostRequest,
    ) {
        match cmd {
            plexi_protocol::HostRequest::SendToPane {
                pane_id,
                text,
                operation_id,
                generated_operation_id,
                submit,
                paste,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=send_to_pane pane_id={pane_id} len={} submit={submit} windows={} response_file={response_file:?}",
                    text.len(),
                    self.windows.len()
                );
                let text_with_newlines = if *paste {
                    text.clone()
                } else {
                    text.replace("\\n", "\n")
                };
                // Set when the reply is owed by `service_pending_submits`
                // instead of by the write below.
                let mut deferred = false;
                let pane_kind = self.windows.iter().find_map(|win| {
                    win.panes.get(pane_id).map(|pane| {
                        if pane.as_terminal().is_some() {
                            "terminal"
                        } else if pane.as_view().is_some() {
                            "view"
                        } else {
                            "unsupported"
                        }
                    })
                });
                // A pane caller is admitted by the broker under its own
                // ceiling; a baseline pane enters with no posture, so
                // `pane.send` falls back to Ask. A pane the person opened is
                // no exception (stint 1285). An outside process drives the
                // pane as itself, attributed and not brokered, like
                // `pane new` (ruling 192). Host input (the palette) is not
                // brokered. The entry refused every unidentified caller.
                // Injected input is not the person's, and the views that
                // receive it hold no grant to send under (stint 1896).
                if matches!(
                    origin,
                    crate::broker::caller::RequestOrigin::InjectedInput(_)
                ) {
                    log::info!(
                        "pane_ipc: send_to_pane: refused origin={} target pane_id={pane_id}",
                        origin.class()
                    );
                    if let Some(rf) = response_file {
                        write_json_response(
                            rf,
                            serde_json::json!({"error": "injected input cannot send to a pane", "error_code": "permission_denied"}),
                        );
                    }
                    return;
                }
                let peer = origin
                    .socket_caller()
                    .and_then(crate::broker::caller::SocketCaller::pane)
                    .and_then(|pane| {
                        self.pane_principal(pane.terminal_pane)
                            .filter(|owner| *owner == pane.authority.principal())
                    });
                let outside = matches!(
                    origin,
                    crate::broker::caller::RequestOrigin::Socket(
                        crate::broker::caller::SocketCaller::External(_)
                    )
                );
                if outside {
                    log::info!(
                        "pane_ipc: send_to_pane: outside caller (principal=external) target pane_id={pane_id}"
                    );
                }
                if matches!(origin, crate::broker::caller::RequestOrigin::Socket(_))
                    && peer.is_none()
                    && !outside
                {
                    if let Some(rf) = response_file {
                        write_json_response(
                            rf,
                            serde_json::json!({"error": "pane send requires a caller in a Plexi pane", "error_code": "permission_denied"}),
                        );
                    }
                    return;
                }
                // A pane whose authority was never established sends nothing
                // under it, and is told why (stint 1632).
                if let Some(Err(error)) = peer
                    .as_ref()
                    .map(|caller| self.pane_ceiling(caller.number()))
                {
                    log::info!("pane_ipc: send_to_pane: caller pane_id={peer:?} refused: {error}");
                    if let Some(rf) = response_file {
                        write_json_response(
                            rf,
                            serde_json::json!({"error": error, "error_code": "permission_denied"}),
                        );
                    }
                    return;
                }
                let caller_and_posture = peer
                    .and_then(|caller| match self.pane_ceiling(caller.number()) {
                        Ok(Some(posture)) => Some((caller, Some(posture))),
                        // Refused, with its reason, above.
                        Err(_) => None,
                        Ok(None) => {
                            log::info!(
                                "pane_ipc: send_to_pane: caller pane_id={} has no posture snapshot — pane.send defaults to broker Ask (target pane_id={pane_id})", caller.number()
                            );
                            Some((caller, None))
                        }
                    });
                if !*generated_operation_id
                    && operation_id.is_some()
                    && caller_and_posture.is_none()
                {
                    log::info!(
                        "pane_send: explicit operation ID refused without a brokered caller"
                    );
                    if let Some(rf) = response_file {
                        write_json_response(
                            rf,
                            serde_json::json!({
                                "error": "explicit operation IDs require a brokered agent caller; this send was not dispatched",
                                "error_code": "idempotency_unavailable"
                            }),
                        );
                    }
                    return;
                }
                let send_operation_id = operation_id
                    .clone()
                    .unwrap_or_else(|| format!("pane-send-{}", uuid::Uuid::new_v4()));
                if send_operation_id.is_empty()
                    || send_operation_id.len() > 128
                    || !send_operation_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                {
                    if let Some(rf) = response_file {
                        write_json_response(
                            rf,
                            serde_json::json!({"error":"invalid operation ID", "error_code":"invalid_argument"}),
                        );
                    }
                    return;
                }
                let pane_send_monitor = match crate::broker::gate::PermissionMonitor::for_profile(
                    &crate::config::config_dir(),
                ) {
                    Ok(monitor) => monitor,
                    Err(error) => {
                        if let Some(rf) = response_file {
                            write_json_response(
                                rf,
                                serde_json::json!({"error": error.to_string(), "error_code": "not_host"}),
                            );
                        }
                        return;
                    }
                };
                // Check operation identity before admission: a different
                // payload must not create another ask under a used ID.
                if let Some((caller, _)) = &caller_and_posture {
                    let monitor = pane_send_monitor.clone();
                    if let Some(existing) = monitor
                        .records_for(&crate::broker::principal::Principal::Pane(caller.clone()))
                        .run(&send_operation_id)
                    {
                        let text_fingerprint = crate::broker::gate::fingerprint_args(
                            &serde_json::json!({"text": text_with_newlines}).to_string(),
                        )
                        .expect("serializing a string produces valid canonical JSON");
                        let input = serde_json::json!({"pane_id": pane_id, "submit": submit, "paste": paste, "text_fingerprint": text_fingerprint, "operation_id": send_operation_id}).to_string();
                        let fingerprint = crate::broker::gate::fingerprint_args(&input)
                            .expect("generated JSON is canonicalizable");
                        let context_id = self
                            .windows
                            .iter()
                            .find(|window| window.panes.contains_key(&caller.number()))
                            .map(|window| window.context_id)
                            .unwrap_or_default();
                        if existing.context_id != Some(context_id)
                            || existing.request_fingerprint.as_deref() != Some(fingerprint.as_str())
                        {
                            if let Some(rf) = response_file {
                                write_json_response(
                                    rf,
                                    serde_json::json!({"error":"operation ID is already bound to another request", "error_code":"operation_id_conflict", "operation_id":send_operation_id}),
                                );
                            }
                            return;
                        }
                        let replay_reply = match existing.state {
                            crate::broker::gate::ContinuationState::Completed => Some(
                                serde_json::json!({"ok":true, "duplicate":true, "operation_id":send_operation_id}),
                            ),
                            crate::broker::gate::ContinuationState::OutcomeUnknown => Some(
                                serde_json::json!({"error":"operation outcome is unknown; do not automatically retry", "error_code":"outcome_unknown", "operation_id":send_operation_id}),
                            ),
                            crate::broker::gate::ContinuationState::Failed
                            | crate::broker::gate::ContinuationState::Canceled => Some(
                                serde_json::json!({"error":"operation has already failed or been cancelled", "error_code":"operation_terminal", "operation_id":send_operation_id}),
                            ),
                            _ => None,
                        };
                        if let Some(reply) = replay_reply {
                            if let Some(rf) = response_file {
                                write_json_response(rf, reply);
                            }
                            return;
                        }
                    }
                }
                let admission = caller_and_posture.map(|(caller, posture)| {
                    let monitor = pane_send_monitor.clone();
                    let root = self
                        .pane_context_authority_root(caller.number())
                        .unwrap_or_else(crate::config::config_dir);
                    // Bind a one-time authorization to the text without putting
                    // terminal input into the permission summary or audit log.
                    let text_fingerprint = crate::broker::gate::fingerprint_args(
                        &serde_json::json!({"text": text_with_newlines}).to_string(),
                    ).expect("serializing a string produces valid canonical JSON");
                    let input = serde_json::json!({"pane_id": pane_id, "submit": submit, "paste": paste, "text_fingerprint": text_fingerprint, "operation_id": send_operation_id}).to_string();
                    let actor = crate::broker::principal::Principal::Pane(caller.clone());
                    let adm = monitor.admit_with_posture(
                        crate::broker::gate::AdmitRequest {
                            call_id: "pane-send",
                            tool: "pane.send",
                            input_json: &input,
                            principal: &actor,
                            actor_scope: crate::broker::ActorScope::Workspace,
                            trust_origin: "host",
                            workspace_root: &root,
                            package_id: "",
                            instance_id: 0,
                            context_id: self
                                .windows
                                .iter()
                                .find(|window| window.panes.contains_key(&caller.number()))
                                .map(|window| window.context_id)
                                .unwrap_or_default(),
                            target_type: crate::broker::TargetType::Capability,
                        },
                        posture.as_ref(),
                    );
                    (caller, adm)
                });
                let result = match admission {
                    Some((_, crate::broker::gate::Admission::Denied { .. })) => {
                        Err("permission_denied: pane send denied by agent posture".to_string())
                    }
                    Some((
                        caller,
                        crate::broker::gate::Admission::Required { pending_request_id },
                    )) => {
                        // A matching request can have only one active waiter;
                        // distinct requests for the same pane remain independent.
                        let old = std::mem::take(&mut self.pending_send_approvals);
                        let mut kept = Vec::with_capacity(old.len());
                        for item in old {
                            if item.pending_request_id == pending_request_id
                                && item.response_file != *response_file
                            {
                                if let Some(ref rf) = item.response_file {
                                    write_json_response(
                                        rf,
                                        serde_json::json!({
                                            "error": "approval_wait_replaced: another caller is waiting on this request",
                                            "pending_request_id": item.pending_request_id,
                                        }),
                                    );
                                }
                            } else {
                                kept.push(item);
                            }
                        }
                        self.pending_send_approvals = kept;
                        if response_file.is_some() {
                            self.pending_send_approvals.push(
                                crate::app::pane_wait::PendingSendApproval {
                                    pending_request_id,
                                    operation_id: send_operation_id.clone(),
                                    owner: caller,
                                    pane_id: *pane_id,
                                    text: text.clone(),
                                    submit: *submit,
                                    paste: *paste,
                                    response_file: response_file.clone(),
                                    origin: origin.clone(),
                                    scope_revision: origin
                                        .socket_caller()
                                        .and_then(crate::broker::caller::SocketCaller::pane)
                                        .map(|pane| pane.authority.scope().revision),
                                    registered_socket: response_file
                                        .as_deref()
                                        .and_then(crate::rpc::ReplyRegistry::connected)
                                        .is_some(),
                                },
                            );
                            deferred = true;
                            self.ctx.request_repaint();
                            Ok(())
                        } else {
                            Err("permission_denied: pane send requires approval".to_string())
                        }
                    }
                    proceed_or_none => {
                        let mut send_run = None;
                        if let Some((
                            caller,
                            crate::broker::gate::Admission::Proceed { fingerprint, .. },
                        )) = &proceed_or_none
                        {
                            let monitor = pane_send_monitor.clone();
                            let context_id = self
                                .windows
                                .iter()
                                .find(|window| window.panes.contains_key(&caller.number()))
                                .map(|window| window.context_id)
                                .unwrap_or_default();
                            let claim = monitor.claim_pane_send(
                                &send_operation_id,
                                caller,
                                context_id,
                                fingerprint,
                            );
                            let reply = match claim {
                                Ok(crate::broker::gate::PaneSendClaim::Claimed(handle)) => {
                                    send_run = Some(handle);
                                    None
                                }
                                Ok(crate::broker::gate::PaneSendClaim::Completed) => Some(
                                    serde_json::json!({"ok":true, "duplicate":true, "operation_id":send_operation_id}),
                                ),
                                Ok(crate::broker::gate::PaneSendClaim::Conflict) => Some(
                                    serde_json::json!({"error":"operation ID is already bound to another request", "error_code":"operation_id_conflict", "operation_id":send_operation_id}),
                                ),
                                Ok(crate::broker::gate::PaneSendClaim::Waiting) => Some(
                                    serde_json::json!({"error":"operation is still waiting for approval", "error_code":"approval_waiting", "operation_id":send_operation_id}),
                                ),
                                Ok(crate::broker::gate::PaneSendClaim::OutcomeUnknown) => Some(
                                    serde_json::json!({"error":"operation outcome is unknown; do not automatically retry", "error_code":"outcome_unknown", "operation_id":send_operation_id}),
                                ),
                                Ok(crate::broker::gate::PaneSendClaim::Failed) => Some(
                                    serde_json::json!({"error":"operation has already failed or been cancelled", "error_code":"operation_terminal", "operation_id":send_operation_id}),
                                ),
                                Err(error) => Some(
                                    serde_json::json!({"error":format!("cannot record pane send before dispatch: {error}"), "error_code":"operation_record_failed", "operation_id":send_operation_id}),
                                ),
                            };
                            if let Some(reply) = reply {
                                if let Some(rf) = response_file {
                                    write_json_response(rf, reply);
                                }
                                return;
                            }
                        }
                        let mut send_res = match pane_kind {
                            None => {
                                log::warn!(
                            "pane_ipc: send_to_pane: pane_id={pane_id} not found in any window"
                        );
                                Err(format!("pane {pane_id} not found"))
                            }
                            Some(_) if *paste && *submit => {
                                Err("--paste and --submit cannot be combined".to_string())
                            }
                            Some("terminal") if *paste => {
                                Err("--paste only applies to view panes".to_string())
                            }
                            Some("terminal") if *submit && self.submit_in_flight(*pane_id) => {
                                // Refuse before typing anything. Two submits racing on
                                // one input line interleave their enters, which is the
                                // exact corruption this verb exists to prevent.
                                log::warn!(
                            "pane_submit: pane_id={pane_id} refused — a submit is already in flight"
                        );
                                Err(format!(
                                    "pane {pane_id} already has a `pane send --submit` in flight"
                                ))
                            }
                            Some("terminal") => match self.resume_standby_pane(*pane_id) {
                                Err(error) => Err(error),
                                Ok(_) => match self
                                    .windows
                                    .iter_mut()
                                    .find_map(|win| win.panes.get_mut(pane_id))
                                    .and_then(crate::host::pane::Pane::as_terminal_mut)
                                {
                                    Some(term) => {
                                        term.backend.process_command(
                                            egui_term::BackendCommand::Write(
                                                text_with_newlines.into_bytes(),
                                            ),
                                        );
                                        if *submit {
                                            self.register_pending_submit(
                                                *pane_id,
                                                response_file.clone(),
                                                text.chars().count(),
                                            );
                                            if proceed_or_none.is_some() {
                                                if let Some(wait) = self.pending_submits.last_mut()
                                                {
                                                    wait.operation = send_run.clone().and_then(|run| origin.socket_caller().and_then(|c| c.pane()).map(|pane| (send_operation_id.clone(), run, crate::host::plugin_timeline::AdmittedScope::of(&pane.authority))));
                                                }
                                            }
                                            deferred = response_file.is_some();
                                        }
                                        Ok(())
                                    }
                                    None => {
                                        Err(format!("pane {pane_id} changed while routing text"))
                                    }
                                },
                            },
                            Some("view") if *submit => {
                                log::warn!(
                                    "pane_submit: pane_id={pane_id} refused — not a terminal pane"
                                );
                                Err(format!(
                            "pane {pane_id} is a view pane; --submit only applies to terminal panes"
                        ))
                            }
                            Some("view") => {
                                if !self.pane_navigate(*pane_id) {
                                    Err(format!("pane {pane_id} could not be focused"))
                                } else {
                                    self.pending_pane_inputs.entry(*pane_id).or_default().push(
                                        egui::RawInput {
                                            events: vec![if *paste {
                                                egui::Event::Paste(text_with_newlines)
                                            } else {
                                                egui::Event::Text(text_with_newlines)
                                            }],
                                            ..Default::default()
                                        },
                                    );
                                    self.ctx.request_repaint();
                                    log::info!(
                                "pane_ipc: send_to_pane: view pane_id={pane_id} paste={paste} text_chars={}",
                                text.chars().count()
                            );
                                    Ok(())
                                }
                            }
                            Some(_) => Err(format!("pane {pane_id} does not accept text input")),
                        };
                        if let Some((
                            caller,
                            crate::broker::gate::Admission::Proceed {
                                grant_id,
                                fingerprint,
                                resource_id,
                                ..
                            },
                        )) = proceed_or_none
                        {
                            let monitor = pane_send_monitor.clone();
                            let actor = crate::broker::principal::RecordOwner::Pane(caller.clone());
                            let resource = resource_id.unwrap_or_default();
                            let use_record = monitor.note_use(
                                &actor,
                                "pane-send",
                                &grant_id,
                                &fingerprint,
                                &resource,
                                &send_operation_id,
                            );
                            let effect_succeeded = send_res.is_ok();
                            let outcome_record = if !*submit || !effect_succeeded {
                                monitor.note_outcome(
                                    send_run.as_ref(),
                                    &actor,
                                    "pane-send",
                                    &grant_id,
                                    &fingerprint,
                                    &resource,
                                    &send_operation_id,
                                    if send_res.is_ok() { "ok" } else { "failed" },
                                    "",
                                    "",
                                )
                            } else {
                                Ok(())
                            };
                            if effect_succeeded {
                                monitor.consume_once(&grant_id, Some(&send_operation_id));
                            }
                            if let Err(error) = use_record.and(outcome_record) {
                                log::error!("pane_send: audit/receipt failed operation={send_operation_id}: {error}");
                                send_res = Err(format!("outcome_unknown: pane send may have been delivered; reconcile operation {send_operation_id}"));
                            }
                        }
                        send_res
                    }
                };
                if let Some(rf) = response_file.as_ref().filter(|_| !deferred) {
                    let json = match result {
                        Ok(()) => r#"{"ok":true}"#.to_string(),
                        Err(ref msg) => format!(
                            "{{\"error\":{}}}",
                            serde_json::to_string(msg).unwrap_or_else(|_| format!("\"{msg}\""))
                        ),
                    };
                    write_response(rf, json.as_bytes());
                }
            }
            plexi_protocol::HostRequest::PaneHeartbeat {
                pane_id,
                every_ms,
                text,
                while_idle_only,
                off,
                response_file,
            } => {
                let result: Result<serde_json::Value, String> = (|| {
                    if *off {
                        self.pane_heartbeats.remove(pane_id);
                        self.mark_workspace_dirty();
                        log::info!("pane_heartbeat: pane_id={pane_id} disabled");
                        Ok(serde_json::json!({"ok": true, "heartbeat": null}))
                    } else {
                        let every_ms = every_ms
                            .ok_or_else(|| "--every is required unless --off is set".to_string())?;
                        let text = text
                            .clone()
                            .ok_or_else(|| "--text is required unless --off is set".to_string())?;
                        if every_ms == 0 {
                            Err("--every must be greater than zero".to_string())
                        } else if !self.windows.iter().any(|window| {
                            window
                                .panes
                                .get(pane_id)
                                .and_then(crate::host::pane::Pane::as_terminal)
                                .is_some()
                        }) {
                            Err(format!("pane {pane_id} is not a terminal pane"))
                        } else {
                            let while_idle_only = while_idle_only.unwrap_or(true);
                            self.pane_heartbeats.insert(
                                *pane_id,
                                crate::app::PaneHeartbeat {
                                    every: std::time::Duration::from_millis(every_ms),
                                    text,
                                    while_idle_only,
                                    next_fire: std::time::Instant::now()
                                        + std::time::Duration::from_millis(every_ms),
                                },
                            );
                            self.mark_workspace_dirty();
                            log::info!(
                                "pane_heartbeat: pane_id={pane_id} configured every_ms={every_ms} while_idle_only={while_idle_only}"
                            );
                            Ok(self.pane_heartbeat_json(*pane_id))
                        }
                    }
                })();
                if let Some(response_file) = response_file {
                    write_json_response(
                        response_file,
                        result.unwrap_or_else(|error| serde_json::json!({"error": error})),
                    );
                }
            }
            plexi_protocol::HostRequest::KeyPane {
                pane_id,
                key,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=key_pane pane_id={pane_id} key_chars={}",
                    key.chars().count()
                );
                if self.refuse_synthetic_approval(
                    &origin,
                    *pane_id,
                    Some(key),
                    None,
                    response_file.as_deref(),
                ) {
                    // Sheet keys from the socket never reach the approval widget.
                } else {
                    // A native view is driven here, in `logic`, past
                    // `raw_input_hook`: mark the pass injected, as host-key
                    // IPC does, so what the view queues is never read as the
                    // person's own input (stint 1979).
                    self.synthetic_input_frame = true;
                    self.synthetic_input_pane = Some(*pane_id);
                    let mut passthrough_raw = None;
                    // Mirror the live dispatch gate (stint 0456): while this
                    // pane's TextInput holds egui focus, keys belong to the
                    // host TextEdit — replay into the real ctx (the passthrough
                    // path below) instead of the plugin's raw KeyEvent path, the
                    // same routing a physical keypress gets.
                    let text_input_focused =
                        crate::app::input_owner::focused_pane_text_surface(&self.ctx, *pane_id);
                    let mut result: Result<serde_json::Value, String> = match self
                        .windows
                        .iter_mut()
                        .find_map(|win| win.panes.get_mut(pane_id))
                    {
                        None => {
                            log::warn!("pane_ipc: key_pane: pane_id={pane_id} not found");
                            Err(format!("pane {pane_id} not found"))
                        }
                        Some(pane) => {
                            if let Some(term) = pane.as_terminal_mut() {
                                let is_enter = key.eq_ignore_ascii_case("enter")
                                    || key.eq_ignore_ascii_case("return");
                                if is_enter && term.is_standby() {
                                    self.resume_standby_pane(*pane_id)
                                        .map(|_| serde_json::json!({"ok": true}))
                                } else {
                                    match crate::app::key_str_to_pty_bytes(key) {
                                        Ok(bytes) => {
                                            log::info!(
                                                "pane_ipc: key_pane: terminal pane_id={pane_id} \
                                                 key_chars={} bytes={}",
                                                key.chars().count(),
                                                bytes.len()
                                            );
                                            term.backend.process_command(
                                                egui_term::BackendCommand::Write(bytes),
                                            );
                                            Ok(serde_json::json!({"ok": true}))
                                        }
                                        Err(e) => {
                                            log::warn!(
                                                "pane_ipc: key_pane: terminal pane_id={pane_id} \
                                                 rejected: {e}"
                                            );
                                            Err(e)
                                        }
                                    }
                                }
                            } else if pane.as_view_mut().is_some()
                                && text_input_focused
                                && key.eq_ignore_ascii_case("escape")
                            {
                                // Escape parity with a live keypress (stint 0460):
                                // a replayed raw Escape lands mid-frame, after the
                                // dispatch gate already ran, so it would fall
                                // through to the ViewActive CloseView binding and
                                // destroy the pane. Deliver it to the plugin's
                                // handle_key instead — the assistant interrupts
                                // its in-flight turn — and never replay it raw.
                                let view_pane = pane.as_view_mut().expect("checked above");
                                match crate::app::drive_native_pane_key(&mut view_pane.runtime, key)
                                {
                                    Ok(disposition) => {
                                        log::info!(
                                        "pane_ipc: key_pane: pane {pane_id} Escape delivered to plugin (text surface focused, CloseView suppressed, result={disposition:?})"
                                    );
                                        Ok(serde_json::json!({
                                            "ok": true,
                                            "disposition": "text_input_escape",
                                        }))
                                    }
                                    Err(e) => Err(e),
                                }
                            } else if pane.as_view_mut().is_some()
                                && text_input_focused
                                && key.eq_ignore_ascii_case("enter")
                                && pane.as_view_mut().is_some_and(|view| {
                                    view.runtime.submit_on_focused_text_input_enter()
                                })
                            {
                                // Bare Enter parity with a live keypress
                                // (stint 1966): a view that submits from its
                                // focused field gets the key before the
                                // TextEdit can swallow it, as in dispatch.
                                let view_pane = pane.as_view_mut().expect("checked above");
                                match crate::app::drive_native_pane_key(&mut view_pane.runtime, key)
                                {
                                    Ok(disposition) => {
                                        log::info!(
                                            "pane_ipc: key_pane: pane {pane_id} Enter submitted from its focused TextInput (result={disposition:?})"
                                        );
                                        if disposition
                                            == crate::app::view_trait::KeyDisposition::Passthrough
                                        {
                                            passthrough_raw =
                                                crate::app::key_str_to_egui_raw_input(key);
                                        }
                                        Ok(serde_json::json!({
                                            "ok": true,
                                            "disposition": "text_input_submit",
                                        }))
                                    }
                                    Err(e) => Err(e),
                                }
                            } else if pane.as_view_mut().is_some() && text_input_focused {
                                match crate::app::key_str_to_egui_raw_input(key) {
                                    Some(raw) => {
                                        log::info!(
                                        "pane_ipc: key_pane: pane {pane_id} routed to its focused TextInput"
                                    );
                                        passthrough_raw = Some(raw);
                                        Ok(serde_json::json!({
                                            "ok": true,
                                            "disposition": "text_input",
                                        }))
                                    }
                                    None => Err(format!(
                                        "key {key:?} does not map to a native plugin key event"
                                    )),
                                }
                            } else if let Some(view_pane) = pane.as_view_mut() {
                                let runtime = &mut view_pane.runtime;
                                match crate::app::drive_native_pane_key(runtime, key) {
                                    Ok(disposition) => {
                                        let disposition_label = match disposition {
                                            crate::app::view_trait::KeyDisposition::Consumed => {
                                                "consumed"
                                            }
                                            crate::app::view_trait::KeyDisposition::Passthrough => {
                                                passthrough_raw =
                                                    crate::app::key_str_to_egui_raw_input(key);
                                                "passthrough"
                                            }
                                        };
                                        log::info!(
                                            "pane_ipc: key_pane: native view pane_id={pane_id} \
                                             key_chars={} disposition={disposition_label}",
                                            key.chars().count()
                                        );
                                        Ok(serde_json::json!({
                                            "ok": true,
                                            "disposition": disposition_label,
                                        }))
                                    }
                                    Err(e) => {
                                        log::warn!("pane_ipc: key_pane: {e}");
                                        Err(e)
                                    }
                                }
                            } else {
                                Err(format!("pane {pane_id}: unknown pane type"))
                            }
                        }
                    };
                    if let Some(raw) = passthrough_raw {
                        if self.pane_navigate(*pane_id) {
                            self.pending_pane_inputs
                                .entry(*pane_id)
                                .or_default()
                                .push(raw);
                            self.ctx.request_repaint();
                        } else {
                            result = Err(format!("pane {pane_id} could not be focused"));
                        }
                    }
                    if let Some(rf) = response_file {
                        let json = match &result {
                            Ok(v) => v.to_string(),
                            Err(msg) => serde_json::json!({"error": msg}).to_string(),
                        };
                        write_response(rf, json.as_bytes());
                    }
                }
            }
            plexi_protocol::HostRequest::DropFile {
                pane_id,
                path_or_url,
                response_file,
            } => {
                let result = (|| {
                    let Some((win_idx, _tile_id)) = self.find_pane_in_any_window(*pane_id) else {
                        return Err(format!("pane {pane_id} not found"));
                    };
                    if !self.pane_navigate(*pane_id) {
                        return Err(format!("pane {pane_id} could not be focused for drop"));
                    }
                    let app = self.windows[win_idx]
                        .panes
                        .get_mut(pane_id)
                        .and_then(crate::host::pane::Pane::as_view_mut)
                        .ok_or_else(|| format!("pane {pane_id} cannot accept this drop"))?;
                    crate::spatial::tiling::dispatch_drop_to_plugin(
                        *pane_id,
                        app,
                        path_or_url,
                        true,
                    )
                })();
                match &result {
                    Ok(_) => log::info!(
                        "drop: delivery accepted pane_id={pane_id} source_kind={}",
                        if path_or_url.contains("://") {
                            "url"
                        } else {
                            "file"
                        }
                    ),
                    Err(error) => {
                        log::info!("drop: delivery rejected pane_id={pane_id} reason={error}")
                    }
                }
                let json = match result {
                    Ok(value) => serde_json::json!({"ok": true, "delivery": value}),
                    Err(error) => serde_json::json!({"error": error}),
                };
                write_json_response(response_file, json);
                self.ctx.request_repaint();
            }
            plexi_protocol::HostRequest::ClickPane {
                pane_id,
                x,
                y,
                button,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=click_pane pane_id={pane_id} x={x} y={y} button={button:?}"
                );
                let location = self.find_pane_in_any_window(*pane_id);
                let click_abs = location.and_then(|(win, tile)| {
                    self.windows[win]
                        .tree
                        .tiles
                        .rect(tile)
                        .map(|rect| rect.min + egui::vec2(*x, *y))
                });
                let assistant = origin
                    .socket_caller()
                    .and_then(|caller| self.assistant_socket_pane(caller))
                    .is_some();
                if assistant
                    && !location.zip(click_abs).is_some_and(|(target, pos)| {
                        self.assistant_pointer_is_within_pane(*pane_id, target, &[pos])
                    })
                {
                    if let Some(path) = response_file {
                        write_json_response(
                            path,
                            serde_json::json!({
                                "ok": false,
                                "error_code": "permission_denied",
                                "error": "Click coordinates must be inside the visible target pane.",
                            }),
                        );
                    }
                    return;
                }
                if self.refuse_synthetic_approval(
                    &origin,
                    *pane_id,
                    None,
                    click_abs,
                    response_file.as_deref(),
                ) {
                    // A socket click on an approval button or surface is not a grant.
                } else {
                    let result: Result<serde_json::Value, String> = (|| {
                        let Some((win_idx, tile_id)) = location else {
                            return Err(format!("pane {pane_id} not found"));
                        };
                        let Some(pane_rect) = self.windows[win_idx].tree.tiles.rect(tile_id) else {
                            return Err(format!(
                                "pane {pane_id}: no known screen rect (pane has not rendered yet)"
                            ));
                        };
                        let Some(is_builtin) = self.windows[win_idx]
                            .panes
                            .get(pane_id)
                            .and_then(crate::host::pane::Pane::as_view)
                            .map(|view_pane| {
                                matches!(
                                    view_pane.runtime,
                                    crate::host::pane::ViewRuntime::Builtin(_)
                                )
                            })
                        else {
                            return Err(format!(
                                "pane {pane_id}: click injection is only supported for view panes"
                            ));
                        };
                        if assistant && is_builtin {
                            // The builtin path queues window-wide pointer events.
                            let error = "The Assistant cannot click in builtin panes.";
                            log::info!("assistant_socket: refused click pane={pane_id}: {error}");
                            return Ok(serde_json::json!({
                                "ok": false,
                                "error_code": "permission_denied",
                                "error": error,
                            }));
                        }
                        if !self.pane_navigate(*pane_id) {
                            return Err(format!("pane {pane_id} could not be focused"));
                        }
                        let abs = pane_rect.min + egui::vec2(*x, *y);
                        let button_str = match button.as_deref() {
                            Some("right") => "right",
                            Some("middle") => "middle",
                            _ => "left",
                        };
                        // NOT a mid-pass `ctx.input_mut()` replay (that pattern only
                        // works for `KeyPane`): egui resolves `Response::clicked()`
                        // once, inside `Context::begin_pass`, strictly before this
                        // dispatch code runs, and discards unconsumed `events` at
                        // the next pass — so a mutated pointer event can never be
                        // recognized as a click. Queue instead, on the plane the
                        // pane's runtime actually consumes:
                        if is_builtin {
                            // Builtin plugins are ordinary egui widgets — nothing
                            // consumes `PendingPaneClick` on their render path, so
                            // queue genuine pointer events through the same
                            // pre-pass raw-input merge `KeyPane` uses
                            // (`raw_input_hook`). egui then resolves an authentic
                            // press/release click on whatever widget owns that
                            // position, exactly as a physical click would.
                            let pointer_button = match button_str {
                                "right" => egui::PointerButton::Secondary,
                                "middle" => egui::PointerButton::Middle,
                                _ => egui::PointerButton::Primary,
                            };
                            let events = vec![
                                egui::Event::PointerMoved(abs),
                                egui::Event::PointerButton {
                                    pos: abs,
                                    button: pointer_button,
                                    pressed: true,
                                    modifiers: egui::Modifiers::default(),
                                },
                                egui::Event::PointerButton {
                                    pos: abs,
                                    button: pointer_button,
                                    pressed: false,
                                    modifiers: egui::Modifiers::default(),
                                },
                            ];
                            self.pending_pane_inputs.entry(*pane_id).or_default().push(
                                egui::RawInput {
                                    events,
                                    ..Default::default()
                                },
                            );
                        } else {
                            // Canvas/Python panes: the render branch
                            // (`wasm_render.rs`) picks the queued click up against
                            // the frame's live widget rect, still through the
                            // pane's real `canvas_transform` inversion.
                            self.pending_pane_clicks.insert(
                                *pane_id,
                                crate::host::pane::PendingPaneClick {
                                    pos: abs,
                                    button: button_str,
                                    phase: crate::host::pane::PointerPhase::Click,
                                },
                            );
                        }
                        self.ctx.request_repaint();
                        log::info!(
                            "pane_ipc: click_pane: pane_id={pane_id} queued at abs=({:.1},{:.1})",
                            abs.x,
                            abs.y
                        );
                        Ok(serde_json::json!({"ok": true}))
                    })();
                    if let Some(rf) = response_file {
                        let json = match &result {
                            Ok(v) => v.to_string(),
                            Err(msg) => serde_json::json!({"error": msg}).to_string(),
                        };
                        write_response(rf, json.as_bytes());
                    }
                }
            }
            plexi_protocol::HostRequest::ClickPaneNode {
                pane_id,
                node_ref,
                response_file,
            } => {
                // Stint 1600: one semantic activation, checked and delivered
                // in this step against the pane's committed tree. No paint
                // runs in between, so a hidden window still gets its answer.
                use crate::host::node_ref::{Activation, ActivationFailure};
                let result: Result<Option<Activation>, ActivationFailure> = (|| {
                    let reference = crate::host::node_ref::NodeRef::parse(node_ref)?;
                    let Some((win_idx, _tile_id)) = self.find_pane_in_any_window(*pane_id) else {
                        return Err(format!("pane {pane_id} not found").into());
                    };
                    let Some(view_pane) = self.windows[win_idx]
                        .panes
                        .get_mut(pane_id)
                        .and_then(crate::host::pane::Pane::as_view_mut)
                    else {
                        return Err(format!(
                            "pane {pane_id} is not a view pane and has no node refs"
                        )
                        .into());
                    };
                    if matches!(
                        view_pane.runtime,
                        crate::host::pane::ViewRuntime::Builtin(_)
                    ) {
                        return Err(format!(
                            "pane {pane_id} {}",
                            crate::host::pane::BUILTIN_HAS_NO_NODE_REFS
                        )
                        .into());
                    }
                    let activation = view_pane
                        .runtime
                        .activate_node(&reference, response_file.as_deref())?;
                    // Focus is host input state: the field can only take it
                    // while its pane owns input. If the pane cannot take
                    // input, the focus request is withdrawn and refused.
                    if matches!(activation, Some(Activation::Focus(_)))
                        && !self.pane_navigate(*pane_id)
                    {
                        if let Some(view_pane) = self.windows[win_idx]
                            .panes
                            .get_mut(pane_id)
                            .and_then(crate::host::pane::Pane::as_view_mut)
                        {
                            view_pane.runtime.cancel_node_focus_request();
                        }
                        return Err(format!("pane {pane_id} could not be focused").into());
                    }
                    self.ctx.request_repaint();
                    Ok(activation)
                })();
                let json = match &result {
                    Ok(None) => return, // The Python checkpoint owns the reply.
                    Ok(Some(activation)) => {
                        log::info!(
                            "pane_ipc: click_pane_node activated pane_id={pane_id} ref={node_ref} activation={activation:?}"
                        );
                        serde_json::json!({"ok": true})
                    }
                    Err(failure @ ActivationFailure::Refused(_)) => {
                        log::info!(
                            "pane_ipc: click_pane_node refused pane_id={pane_id} ref={node_ref} reason={failure}"
                        );
                        serde_json::json!({"error": failure.to_string(), "delivered": false})
                    }
                    Err(failure @ ActivationFailure::DeliveredThenFailed(_)) => {
                        log::warn!(
                            "pane_ipc: click_pane_node failed after delivery pane_id={pane_id} ref={node_ref} reason={failure}"
                        );
                        serde_json::json!({"error": failure.to_string(), "delivered": true})
                    }
                };
                if let Some(rf) = response_file {
                    write_response(rf, json.to_string().as_bytes());
                }
            }
            plexi_protocol::HostRequest::DragPane {
                pane_id,
                from,
                from_node,
                to,
                to_node,
                steps,
                button,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=drag_pane pane_id={pane_id} from={from:?} from_node={from_node:?} \
                     to={to:?} to_node={to_node:?} steps={steps:?} button={button:?}"
                );
                let assistant = origin
                    .socket_caller()
                    .and_then(|caller| self.assistant_socket_pane(caller))
                    .is_some();
                let result: Result<serde_json::Value, String> = (|| {
                    let Some((win_idx, tile_id)) = self.find_pane_in_any_window(*pane_id) else {
                        return Err(format!("pane {pane_id} not found"));
                    };
                    let Some(pane_rect) = self.windows[win_idx].tree.tiles.rect(tile_id) else {
                        return Err(format!(
                            "pane {pane_id}: no known screen rect (pane has not rendered yet)"
                        ));
                    };
                    let Some(view_pane) = self.windows[win_idx]
                        .panes
                        .get_mut(pane_id)
                        .and_then(crate::host::pane::Pane::as_view_mut)
                    else {
                        return Err(format!(
                            "pane {pane_id}: drag injection is only supported for view panes"
                        ));
                    };
                    let is_builtin = matches!(
                        view_pane.runtime,
                        crate::host::pane::ViewRuntime::Builtin(_)
                    );
                    // Resolve each endpoint to an absolute screen position:
                    // pane-pixel coordinates directly, or the cached bounds
                    // center of the node a ref names, resolved on the pane's
                    // committed tree here at dispatch. A stale ref or a node
                    // without recorded bounds fails loudly — a drag must
                    // never silently guess.
                    let mut resolve = |px: &Option<[f32; 2]>,
                                       node: &Option<String>,
                                       which: &str|
                     -> Result<egui::Pos2, String> {
                        match (px, node) {
                            (Some(_), Some(_)) => Err(format!(
                                "drag {which}: give pixel coordinates or a node ref, not both"
                            )),
                            (Some([x, y]), None) => Ok(pane_rect.min + egui::vec2(*x, *y)),
                            (None, Some(node_ref)) => {
                                let reference = crate::host::node_ref::NodeRef::parse(node_ref)
                                    .map_err(|e| format!("drag {which}: {e}"))?;
                                let node_id = view_pane
                                    .runtime
                                    .resolve_node(&reference)
                                    .map_err(|e| format!("drag {which}: {e}"))?
                                    .to_string();
                                let state = view_pane.semantic_state();
                                let Some(node) = state.nodes.iter().find(|n| n.id == node_id)
                                else {
                                    return Err(format!(
                                        "drag {which}: node {node_id} not found in this pane's current tree"
                                    ));
                                };
                                let Some([x0, y0, x1, y1]) = node.bounds else {
                                    return Err(format!(
                                        "drag {which}: node {node_id} has no rendered bounds; \
                                         target it by pixel coordinates instead"
                                    ));
                                };
                                Ok(egui::pos2(
                                    ((x0 + x1) / 2.0) as f32,
                                    ((y0 + y1) / 2.0) as f32,
                                ))
                            }
                            (None, None) => Err(format!(
                                "drag {which}: missing endpoint — set `{which}` = [x, y] or `{which}_node`"
                            )),
                        }
                    };
                    let from_abs = resolve(from, from_node, "from")?;
                    let to_abs = resolve(to, to_node, "to")?;
                    if assistant && is_builtin {
                        let error = if self.assistant_pointer_is_within_pane(
                            *pane_id,
                            (win_idx, tile_id),
                            &[from_abs, to_abs],
                        ) {
                            // The builtin path replays raw input across several
                            // frames, where the pane's geometry can change.
                            "The Assistant cannot drag in builtin panes."
                        } else {
                            "Drag endpoints must be inside the visible target pane."
                        };
                        log::info!("assistant_socket: refused drag pane={pane_id}: {error}");
                        return Ok(serde_json::json!({
                            "ok": false,
                            "error_code": "permission_denied",
                            "error": error,
                        }));
                    }
                    let steps = steps.unwrap_or(8).clamp(1, 256);
                    let button_str = match button.as_deref() {
                        Some("right") => "right",
                        Some("middle") => "middle",
                        _ => "left",
                    };
                    if !self.pane_navigate(*pane_id) {
                        return Err(format!("pane {pane_id} could not be focused"));
                    }
                    let lerp = |t: f32| from_abs + (to_abs - from_abs) * t;
                    // Press, `steps` intermediate moves, release — one entry
                    // per frame on the plane the pane's runtime consumes.
                    if is_builtin {
                        let pointer_button = match button_str {
                            "right" => egui::PointerButton::Secondary,
                            "middle" => egui::PointerButton::Middle,
                            _ => egui::PointerButton::Primary,
                        };
                        let press = |pos: egui::Pos2, pressed: bool| egui::RawInput {
                            events: vec![
                                egui::Event::PointerMoved(pos),
                                egui::Event::PointerButton {
                                    pos,
                                    button: pointer_button,
                                    pressed,
                                    modifiers: egui::Modifiers::default(),
                                },
                            ],
                            ..Default::default()
                        };
                        let mut frames = std::collections::VecDeque::new();
                        frames.push_back(press(from_abs, true));
                        for i in 1..=steps {
                            frames.push_back(egui::RawInput {
                                events: vec![egui::Event::PointerMoved(lerp(
                                    i as f32 / (steps + 1) as f32,
                                ))],
                                ..Default::default()
                            });
                        }
                        frames.push_back(press(to_abs, false));
                        self.pending_pane_pointer_frames.insert(*pane_id, frames);
                    } else {
                        use crate::host::pane::{PendingPaneClick, PointerPhase};
                        let sample = |pos: egui::Pos2, phase: PointerPhase| PendingPaneClick {
                            pos,
                            button: button_str,
                            phase,
                        };
                        let mut samples = std::collections::VecDeque::new();
                        samples.push_back(sample(from_abs, PointerPhase::Press));
                        for i in 1..=steps {
                            samples.push_back(sample(
                                lerp(i as f32 / (steps + 1) as f32),
                                PointerPhase::Move,
                            ));
                        }
                        samples.push_back(sample(to_abs, PointerPhase::Release));
                        self.pending_pane_drags.insert(*pane_id, samples);
                    }
                    self.ctx.request_repaint();
                    log::info!(
                        "pane_ipc: drag_pane: pane_id={pane_id} queued {} frames \
                         from=({:.1},{:.1}) to=({:.1},{:.1}) button={button_str}",
                        steps + 2,
                        from_abs.x,
                        from_abs.y,
                        to_abs.x,
                        to_abs.y
                    );
                    Ok(serde_json::json!({"ok": true, "frames": steps + 2}))
                })();
                if let Some(rf) = response_file {
                    let json = match &result {
                        Ok(v) => v.to_string(),
                        Err(msg) => serde_json::json!({"error": msg}).to_string(),
                    };
                    crate::rpc::write_response(rf, json.as_bytes());
                }
            }
            _ => log::error!("pane_ipc: handle_input_request: misrouted request, dropping"),
        }
    }
}
