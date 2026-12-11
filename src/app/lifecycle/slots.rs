//! Pane slots, pane messages and pane results.

use crate::app::PlexiApp;
use crate::host::pane_lifecycle::PaneLifecycleEvent;
use crate::rpc::write_json_response;
use crate::rpc::write_response;

const MAX_SLOT_CONTENT_SIZE: usize = 10 * 1024 * 1024;

fn slot_error(response_file: &str, message: impl Into<String>) {
    write_json_response(
        response_file,
        serde_json::json!({
            "ok": false,
            "error": message.into(),
        }),
    );
}

fn slot_read_error(response_file: &str, message: impl Into<String>) {
    write_json_response(
        &format!("{response_file}.err"),
        serde_json::json!({
            "ok": false,
            "error": message.into(),
        }),
    );
}

fn validate_slot_name(slot_name: &str) -> Result<(), String> {
    if slot_name.is_empty() {
        return Err("slot name cannot be empty".to_string());
    }
    if slot_name == "." || slot_name == ".." || slot_name.contains('/') || slot_name.contains('\\')
    {
        return Err(format!("invalid slot name '{slot_name}'"));
    }
    Ok(())
}

fn slot_base_dir(context_root: Option<&std::path::Path>) -> std::path::PathBuf {
    match context_root {
        Some(root) => root
            .join(crate::config::workspace_channel_dir())
            .join("slots"),
        None => crate::config::config_dir().join("slots"),
    }
}

pub(super) fn pane_slots_json(pane: &crate::host::pane::Pane) -> serde_json::Value {
    match pane.slots() {
        Some(slots) => {
            let obj = slots
                .iter()
                .map(|(name, path)| {
                    (
                        name.clone(),
                        serde_json::Value::String(path.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            serde_json::Value::Object(obj)
        }
        None => serde_json::Value::Object(serde_json::Map::new()),
    }
}

fn slot_list_entries(
    slots: &std::collections::HashMap<String, std::path::PathBuf>,
) -> Vec<serde_json::Value> {
    let mut entries: Vec<serde_json::Value> = slots
        .iter()
        .map(|(name, path)| {
            let metadata = std::fs::metadata(path).ok();
            let size = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified = metadata
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
            serde_json::json!({
                "name": name,
                "path": path.to_string_lossy(),
                "size": size,
                "modified": modified,
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        a.get("name")
            .and_then(|v| v.as_str())
            .cmp(&b.get("name").and_then(|v| v.as_str()))
    });
    entries
}

impl PlexiApp {
    pub(super) fn handle_slot_request(
        &mut self,
        origin: crate::broker::caller::RequestOrigin,
        cmd: &plexi_protocol::HostRequest,
    ) {
        match cmd {
            plexi_protocol::HostRequest::SlotWrite {
                pane_id,
                slot_name,
                content,
                append,
                replace,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=slot_write pane_id={pane_id} slot={slot_name:?} bytes={} append={append} replace={replace}",
                    content.len()
                );
                match self.write_pane_slot_internal(*pane_id, slot_name, content, *append, *replace)
                {
                    Ok((absolute, size)) => {
                        write_json_response(
                            response_file,
                            serde_json::json!({
                                "ok": true,
                                "name": slot_name,
                                "path": absolute.to_string_lossy(),
                                "size": size,
                            }),
                        );
                    }
                    Err(msg) => slot_error(response_file, msg),
                }
            }
            plexi_protocol::HostRequest::SlotWait {
                pane_id,
                slot_name,
                pattern,
                timeout_secs,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=slot_wait pane_id={pane_id} slot={slot_name:?} pattern_chars={} timeout_secs={timeout_secs}", pattern.chars().count()
                );
                if let Err(msg) = validate_slot_name(slot_name) {
                    slot_read_error(response_file, msg);
                    return;
                }
                // Bounded above MAX_WAIT_TIMEOUT_SECS: Duration::from_secs_f64
                // panics on finite values beyond Duration's range, and the
                // host must never trust the client to have pre-validated.
                if !timeout_secs.is_finite()
                    || *timeout_secs < 0.0
                    || *timeout_secs > crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS
                {
                    slot_read_error(
                        response_file,
                        format!(
                            "--timeout must be a non-negative number of seconds at most {}, got {timeout_secs}",
                            crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS
                        ),
                    );
                    return;
                }
                let regex = match regex::Regex::new(pattern) {
                    Ok(regex) => regex,
                    Err(e) => {
                        slot_read_error(
                            response_file,
                            format!("invalid --until pattern {pattern:?}: {e}"),
                        );
                        return;
                    }
                };
                // Level-triggered: a value that already matches answers now,
                // even if an ephemeral worker pane already exited 0 and closed.
                if let Some(path) = self.tracked_slot_path(*pane_id, slot_name) {
                    match std::fs::read(&path) {
                        Ok(bytes) => {
                            if regex.is_match(&String::from_utf8_lossy(&bytes)) {
                                log::info!(
                                    "pane_slot_wait: pane_id={pane_id} slot={slot_name:?} pattern_chars={} already matched {} bytes",
                                    pattern.chars().count(),
                                    bytes.len()
                                );
                                write_response(response_file, &bytes);
                                return;
                            }
                        }
                        Err(e) => {
                            slot_read_error(
                                response_file,
                                format!("could not read slot '{slot_name}': {e}"),
                            );
                            return;
                        }
                    }
                }
                let Some(pane) = self.windows.iter().find_map(|win| win.panes.get(pane_id)) else {
                    slot_read_error(response_file, format!("pane {pane_id} not found"));
                    return;
                };
                if pane.slots().is_none() {
                    slot_read_error(
                        response_file,
                        format!("pane {pane_id} does not support slots"),
                    );
                    return;
                }
                let expires_at =
                    std::time::Instant::now() + std::time::Duration::from_secs_f64(*timeout_secs);
                log::info!(
                    "pane_slot_wait: pane_id={pane_id} slot={slot_name:?} pattern_chars={} parked for {timeout_secs}s", pattern.chars().count()
                );
                self.pending_slot_waits
                    .push(crate::app::pane_wait::PendingSlotWait {
                        pane_id: *pane_id,
                        slot_name: slot_name.clone(),
                        pattern: regex,
                        response_file: response_file.clone(),
                        expires_at,
                    });
            }
            plexi_protocol::HostRequest::PaneMessageSend {
                pane_id,
                payload,
                submit,
                response_file,
            } => {
                // The sender is the host-classified caller's pane (stint 1285).
                let from_pane_id = origin
                    .socket_caller()
                    .and_then(crate::broker::caller::SocketCaller::pane)
                    .map(|pane| pane.visible_pane);
                log::info!(
                    "pane_ipc: kind=pane_message_send pane_id={pane_id} from_pane_id={from_pane_id:?} submit={submit}"
                );
                let Some((win_idx, _)) = self.find_pane_in_any_window(*pane_id) else {
                    crate::rpc::write_json_response(
                        response_file,
                        serde_json::json!({
                            "ok": false,
                            "error": format!("pane {pane_id} not found"),
                        }),
                    );
                    return;
                };
                let (message_id, delivered_to_waiter) =
                    self.enqueue_pane_message(*pane_id, from_pane_id, payload.clone());
                let mut woke = false;
                if *submit && !delivered_to_waiter {
                    let can_wake = (self.agent_reports_idle(*pane_id)
                        || self.agent_rests_at_prompt(*pane_id))
                        && !self.submit_in_flight(*pane_id);
                    if can_wake {
                        if let Some(term) = self.windows[win_idx]
                            .panes
                            .get_mut(pane_id)
                            .and_then(crate::host::pane::Pane::as_terminal_mut)
                        {
                            let sender_label = from_pane_id
                                .map(|id| id.to_string())
                                .unwrap_or_else(|| "external".to_string());
                            let notice = format!(
                                "[plexi message from pane {sender_label}] run `plexi pane message recv`"
                            );
                            term.backend
                                .process_command(egui_term::BackendCommand::Write(
                                    notice.clone().into_bytes(),
                                ));
                            self.register_pending_submit(*pane_id, None, notice.chars().count());
                            woke = true;
                            log::info!(
                                "pane_message_send: pane_id={pane_id} from_pane_id={from_pane_id:?} id={message_id} woke idle agent"
                            );
                        }
                    } else {
                        log::info!(
                            "pane_message_send: pane_id={pane_id} from_pane_id={from_pane_id:?} id={message_id} queued without wake (busy or non-terminal)"
                        );
                    }
                }

                let queue_len = self.pane_mailboxes.get(pane_id).map_or(0, |q| q.len());
                let status = if delivered_to_waiter || woke {
                    "delivered"
                } else {
                    "queued"
                };
                crate::rpc::write_json_response(
                    response_file,
                    serde_json::json!({
                        "ok": true,
                        "status": status,
                        "state": status,
                        "pane_id": pane_id,
                        "from_pane_id": from_pane_id,
                        "sender_pane_id": from_pane_id,
                        "message_id": message_id,
                        "queue_len": queue_len,
                        "woke": woke,
                    }),
                );
            }
            plexi_protocol::HostRequest::PaneMessageRecv {
                pane_id,
                wait,
                timeout_secs,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=pane_message_recv pane_id={pane_id} wait={wait} timeout={timeout_secs}"
                );
                if *wait
                    && (!timeout_secs.is_finite()
                        || *timeout_secs < 0.0
                        || *timeout_secs > crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS)
                {
                    slot_read_error(
                        response_file,
                        format!(
                            "--timeout must be a non-negative number of seconds at most {}, got {timeout_secs}",
                            crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS
                        ),
                    );
                    return;
                }
                if self.find_pane_in_any_window(*pane_id).is_none() {
                    slot_read_error(response_file, format!("pane {pane_id} not found"));
                    return;
                }
                let has_messages = self
                    .pane_mailboxes
                    .get(pane_id)
                    .is_some_and(|q| !q.is_empty());
                if !*wait || has_messages {
                    let drained = self.drain_pane_messages(*pane_id);
                    let mut bytes = serde_json::to_vec(&drained).unwrap_or_else(|_| b"[]".to_vec());
                    bytes.push(b'\n');
                    log::info!(
                        "pane_message_recv: pane_id={pane_id} satisfied immediately count={}",
                        drained.len()
                    );
                    write_response(response_file, &bytes);
                    return;
                }
                let expires_at =
                    std::time::Instant::now() + std::time::Duration::from_secs_f64(*timeout_secs);
                log::info!("pane_message_recv: pane_id={pane_id} parked for {timeout_secs}s");
                self.pending_message_recvs
                    .push(crate::app::pane_wait::PendingMessageRecv {
                        pane_id: *pane_id,
                        response_file: response_file.clone(),
                        expires_at,
                    });
            }
            plexi_protocol::HostRequest::PaneResultSchemaSet {
                pane_id,
                schema,
                response_file,
            } => {
                log::info!("pane_ipc: kind=pane_result_schema_set pane_id={pane_id}");
                let win_info = self.find_pane_in_any_window(*pane_id);
                if win_info.is_none() && !self.pane_results.contains_key(pane_id) {
                    log::warn!("pane_result: schema set rejected — pane {pane_id} not found");
                    write_json_response(
                        response_file,
                        serde_json::json!({
                            "ok": false,
                            "error_code": "pane_not_found",
                            "error": format!("pane {pane_id} not found"),
                        }),
                    );
                    return;
                }
                let base_dir = win_info
                    .and_then(|(win_idx, _)| self.windows.get(win_idx))
                    .map(|w| w.path.clone());
                match self
                    .pane_results
                    .entry(*pane_id)
                    .or_default()
                    .set_schema(schema.clone(), base_dir.as_deref())
                {
                    Ok(normalized) => {
                        log::info!("pane_result: schema set for pane_id={pane_id}");
                        write_json_response(
                            response_file,
                            serde_json::json!({
                                "ok": true,
                                "pane_id": pane_id,
                                "schema": normalized,
                            }),
                        );
                    }
                    Err(msg) => {
                        log::warn!("pane_result: invalid schema for pane_id={pane_id}: {msg}");
                        write_json_response(
                            response_file,
                            serde_json::json!({
                                "ok": false,
                                "pane_id": pane_id,
                                "error_code": "invalid_schema",
                                "error": msg,
                            }),
                        );
                    }
                }
            }
            plexi_protocol::HostRequest::PaneResultWrite {
                pane_id,
                payload,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=pane_result_write pane_id={pane_id} bytes={}",
                    payload.len()
                );
                let pane_alive = self.find_pane_in_any_window(*pane_id).is_some();
                if !pane_alive && !self.pane_results.contains_key(pane_id) {
                    log::warn!("pane_result: write rejected — pane {pane_id} not found");
                    write_json_response(
                        response_file,
                        serde_json::json!({
                            "ok": false,
                            "pane_id": pane_id,
                            "error_code": "pane_not_found",
                            "error": format!("pane {pane_id} not found"),
                        }),
                    );
                    return;
                }
                match self
                    .pane_results
                    .entry(*pane_id)
                    .or_default()
                    .write_payload(payload)
                {
                    Ok((turn, committed)) => {
                        log::info!(
                            "pane_result: valid result committed for pane_id={pane_id} turn={turn}"
                        );
                        write_json_response(
                            response_file,
                            serde_json::json!({
                                "ok": true,
                                "pane_id": pane_id,
                                "result": committed,
                            }),
                        );
                        self.complete_result_waits(*pane_id);
                    }
                    Err(err) => {
                        log::warn!(
                            "pane_result: rejected write for pane_id={pane_id} code={} error={}",
                            err.error_code(),
                            err.message()
                        );
                        write_json_response(
                            response_file,
                            serde_json::json!({
                                "ok": false,
                                "pane_id": pane_id,
                                "error_code": err.error_code(),
                                "error": err.message(),
                                "validation_errors": err.validation_errors(),
                            }),
                        );
                    }
                }
            }
            plexi_protocol::HostRequest::PaneResultRead {
                pane_id,
                wait,
                timeout_secs,
                turn,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=pane_result_read pane_id={pane_id} wait={wait} timeout={timeout_secs} turn={turn:?}"
                );
                if *wait
                    && (!timeout_secs.is_finite()
                        || *timeout_secs < 0.0
                        || *timeout_secs > crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS)
                {
                    write_json_response(
                        &format!("{response_file}.err"),
                        serde_json::json!({
                            "ok": false,
                            "error_code": "invalid_timeout",
                            "error": format!(
                                "--timeout must be a non-negative number of seconds at most {}, got {timeout_secs}",
                                crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS
                            ),
                        }),
                    );
                    return;
                }
                if self.child_result_events.contains_key(pane_id) {
                    self.mark_child_result_delivered(*pane_id);
                }
                if let Some(turn) = *turn {
                    let state = self.pane_results.get(pane_id);
                    match state.and_then(|state| state.result(turn)) {
                        Some(found) => {
                            log::info!("pane_result_read: pane_id={pane_id} turn={turn} read");
                            write_response(
                                response_file,
                                &crate::host::pane_result::read_reply(found),
                            );
                        }
                        None => {
                            let latest = state.and_then(|s| s.latest()).map_or(0, |(t, _)| t);
                            log::info!("pane_result_read: pane_id={pane_id} turn={turn} has no result (latest {latest})");
                            write_json_response(
                                &format!("{response_file}.err"),
                                serde_json::json!({
                                    "ok": false,
                                    "error_code": "no_result_yet",
                                    "error": format!("pane {pane_id} has no result for turn {turn} (latest result is turn {latest})"),
                                }),
                            );
                        }
                    }
                    return;
                }
                let found = self.pane_results.get(pane_id).and_then(|state| {
                    if *wait {
                        state.settled()
                    } else {
                        state.latest()
                    }
                    .map(crate::host::pane_result::read_reply)
                });
                if let Some(bytes) = found {
                    self.mark_child_result_delivered(*pane_id);
                    log::info!(
                        "pane_result_read: pane_id={pane_id} satisfied immediately ({} bytes)",
                        bytes.len()
                    );
                    write_response(response_file, &bytes);
                    return;
                }
                if let Some(reply) = self.unreported_result_reply(*pane_id) {
                    log::info!("pane_result_read: pane_id={pane_id} exited without a result");
                    write_json_response(&format!("{response_file}.err"), reply);
                    return;
                }
                let pane_alive = self.find_pane_in_any_window(*pane_id).is_some();
                let known_state = self.pane_results.get(pane_id);
                if !pane_alive && known_state.is_none() {
                    log::warn!("pane_result_read: pane_id={pane_id} not found");
                    write_json_response(
                        &format!("{response_file}.err"),
                        serde_json::json!({
                            "ok": false,
                            "error_code": "pane_not_found",
                            "error": format!("pane {pane_id} not found"),
                        }),
                    );
                    return;
                }
                if *wait {
                    let expires_at = std::time::Instant::now()
                        + std::time::Duration::from_secs_f64(*timeout_secs);
                    log::info!("pane_result_read: pane_id={pane_id} parked for {timeout_secs}s");
                    self.pending_result_waits
                        .push(crate::app::pane_wait::PendingResultWait {
                            pane_id: *pane_id,
                            response_file: response_file.clone(),
                            expires_at,
                        });
                    return;
                }
                if let Some(reason) = known_state.and_then(|s| s.last_invalid_error.as_deref()) {
                    log::info!(
                        "pane_result_read: pane_id={pane_id} no valid result (last write invalid: {reason})"
                    );
                    write_json_response(
                        &format!("{response_file}.err"),
                        serde_json::json!({
                            "ok": false,
                            "error_code": "invalid_result",
                            "error": format!(
                                "no valid result for pane {pane_id} (last write rejected: {reason})"
                            ),
                        }),
                    );
                } else {
                    log::info!("pane_result_read: pane_id={pane_id} no result yet");
                    write_json_response(
                        &format!("{response_file}.err"),
                        serde_json::json!({
                            "ok": false,
                            "error_code": "no_result_yet",
                            "error": format!("no result yet for pane {pane_id}"),
                        }),
                    );
                }
            }
            plexi_protocol::HostRequest::SlotRead {
                pane_id,
                slot_name,
                response_file,
            } => {
                log::info!("pane_ipc: kind=slot_read pane_id={pane_id} slot={slot_name:?}");
                if let Err(msg) = validate_slot_name(slot_name) {
                    slot_read_error(response_file, msg);
                    return;
                }
                let path = self
                    .windows
                    .iter()
                    .find_map(|win| win.panes.get(pane_id))
                    .and_then(|pane| pane.slots())
                    .and_then(|slots| slots.get(slot_name).cloned())
                    .or_else(|| {
                        self.closed_pane_slots
                            .get(pane_id)
                            .and_then(|slots| slots.get(slot_name).cloned())
                    });
                let Some(path) = path else {
                    slot_read_error(response_file, format!("slot '{slot_name}' not found"));
                    return;
                };
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        write_response(response_file, &bytes);
                    }
                    Err(e) => {
                        slot_read_error(
                            response_file,
                            format!("could not read slot '{slot_name}': {e}"),
                        );
                    }
                }
            }
            plexi_protocol::HostRequest::SlotList {
                pane_id,
                response_file,
            } => {
                log::info!("pane_ipc: kind=slot_list pane_id={pane_id}");
                let slots = self
                    .windows
                    .iter()
                    .find_map(|win| win.panes.get(pane_id))
                    .and_then(|pane| pane.slots())
                    .or_else(|| self.closed_pane_slots.get(pane_id));
                match slots {
                    Some(slots) => {
                        write_json_response(
                            response_file,
                            serde_json::Value::Array(slot_list_entries(slots)),
                        );
                    }
                    None => slot_error(response_file, format!("pane {pane_id} not found")),
                }
            }
            plexi_protocol::HostRequest::SlotDelete {
                pane_id,
                slot_name,
                response_file,
            } => {
                log::info!("pane_ipc: kind=slot_delete pane_id={pane_id} slot={slot_name:?}");
                if let Err(msg) = validate_slot_name(slot_name) {
                    slot_error(response_file, msg);
                    return;
                }
                let target = self.windows.iter().enumerate().find_map(|(idx, win)| {
                    if win.panes.contains_key(pane_id) {
                        Some((idx, win.context_id))
                    } else {
                        None
                    }
                });
                let Some((win_idx, context_id)) = target else {
                    slot_error(response_file, format!("pane {pane_id} not found"));
                    return;
                };
                let context_root = self
                    .router
                    .iter()
                    .find(|ctx| ctx.context_id == context_id)
                    .map(|ctx| ctx.root.clone());
                let fallback_path = slot_base_dir(context_root.as_deref())
                    .join(pane_id.to_string())
                    .join(slot_name);
                let Some(pane) = self.windows[win_idx].panes.get_mut(pane_id) else {
                    slot_error(response_file, format!("pane {pane_id} not found"));
                    return;
                };
                let Some(slots) = pane.slots_mut() else {
                    slot_error(
                        response_file,
                        format!("pane {pane_id} does not support slots"),
                    );
                    return;
                };
                let path = slots.remove(slot_name).unwrap_or(fallback_path);
                let removed = if path.exists() {
                    match std::fs::remove_file(&path) {
                        Ok(()) => true,
                        Err(e) => {
                            slot_error(
                                response_file,
                                format!("could not delete slot '{slot_name}': {e}"),
                            );
                            return;
                        }
                    }
                } else {
                    false
                };
                self.mark_workspace_dirty();
                write_json_response(
                    response_file,
                    serde_json::json!({
                        "ok": true,
                        "name": slot_name,
                        "removed": removed,
                    }),
                );
            }
            plexi_protocol::HostRequest::WorkspaceCleanSlots {
                dry_run,
                response_file,
            } => {
                log::info!("pane_ipc: kind=workspace_clean_slots dry_run={dry_run}");
                let live_panes: std::collections::HashSet<u64> = self
                    .windows
                    .iter()
                    .flat_map(|win| win.panes.keys().copied())
                    .collect();
                let live_slot_paths: std::collections::HashSet<std::path::PathBuf> = self
                    .windows
                    .iter()
                    .flat_map(|win| win.panes.values())
                    .filter_map(|pane| pane.slots())
                    .flat_map(|slots| slots.values().cloned())
                    .collect();
                let mut roots = vec![crate::config::config_dir().join("slots")];
                for root in self.router.iter().map(|ctx| &ctx.root) {
                    roots.push(slot_base_dir(Some(root)));
                }
                roots.sort();
                roots.dedup();

                let mut paths = Vec::new();
                for root in roots {
                    let Ok(entries) = std::fs::read_dir(&root) else {
                        continue;
                    };
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if !path.is_dir() {
                            continue;
                        }
                        let Some(pane_id) = entry.file_name().to_string_lossy().parse::<u64>().ok()
                        else {
                            continue;
                        };
                        if !live_panes.contains(&pane_id) {
                            paths.push(path);
                            continue;
                        }
                        let has_live_slots = live_slot_paths
                            .iter()
                            .any(|slot_path| slot_path.parent() == Some(path.as_path()));
                        if !has_live_slots {
                            paths.push(path);
                            continue;
                        }
                        let Ok(slot_entries) = std::fs::read_dir(&path) else {
                            continue;
                        };
                        for slot_entry in slot_entries.flatten() {
                            let slot_path = slot_entry.path();
                            if !live_slot_paths.contains(&slot_path) {
                                paths.push(slot_path);
                            }
                        }
                    }
                }
                paths.sort();
                let mut cleaned = Vec::new();
                let mut clean_error = None;
                for path in paths {
                    if !*dry_run {
                        let remove_result = if path.is_dir() {
                            std::fs::remove_dir_all(&path)
                        } else {
                            std::fs::remove_file(&path)
                        };
                        if let Err(e) = remove_result {
                            clean_error = Some(format!(
                                "could not remove slot path {}: {e}",
                                path.display()
                            ));
                            break;
                        }
                    }
                    cleaned.push(path.to_string_lossy().into_owned());
                }
                if let Some(error) = clean_error {
                    slot_error(response_file, error);
                    return;
                }
                write_json_response(
                    response_file,
                    serde_json::json!({
                        "ok": true,
                        "dry_run": dry_run,
                        "paths": cleaned,
                    }),
                );
            }
            _ => log::error!("pane_ipc: handle_slot_request: misrouted request, dropping"),
        }
    }

    pub(crate) fn write_pane_slot_internal(
        &mut self,
        pane_id: u64,
        slot_name: &str,
        content: &[u8],
        append: bool,
        replace: bool,
    ) -> Result<(std::path::PathBuf, u64), String> {
        validate_slot_name(slot_name)?;
        if append && replace {
            return Err("use only one of append or replace".to_string());
        }
        if content.len() > MAX_SLOT_CONTENT_SIZE {
            return Err(format!(
                "slot '{slot_name}' content size {} exceeds 10485760 bytes",
                content.len()
            ));
        }
        let target = self.windows.iter().enumerate().find_map(|(idx, win)| {
            if win.panes.contains_key(&pane_id) {
                Some((idx, win.context_id))
            } else {
                None
            }
        });
        let Some((win_idx, context_id)) = target else {
            return Err(format!("pane {pane_id} not found"));
        };
        let context_root = self
            .router
            .iter()
            .find(|ctx| ctx.context_id == context_id)
            .map(|ctx| ctx.root.clone());
        let slot_dir = slot_base_dir(context_root.as_deref()).join(pane_id.to_string());
        let slot_path = slot_dir.join(slot_name);
        let Some(pane) = self.windows[win_idx].panes.get_mut(&pane_id) else {
            return Err(format!("pane {pane_id} not found"));
        };
        if slot_name == "completed" {
            if let Some(t) = pane.as_terminal_mut() {
                t.agent_completed = true;
                t.turn_since_completed = false;
            }
        }
        let Some(slots) = pane.slots_mut() else {
            return Err(format!("pane {pane_id} does not support slots"));
        };
        let tracked_path = slots.get(slot_name).cloned();
        let existing_path = tracked_path.clone().unwrap_or_else(|| slot_path.clone());
        let write_path = if append {
            tracked_path.clone().unwrap_or(slot_path)
        } else {
            slot_path
        };
        let exists = tracked_path.as_ref().is_some_and(|path| path.exists());
        if exists && !append && !replace {
            return Err(format!(
                "slot '{slot_name}' already exists — use --append to add to it or --replace to overwrite it"
            ));
        }
        if append {
            let existing_size = std::fs::metadata(&existing_path)
                .map(|m| m.len())
                .unwrap_or(0);
            let final_size = existing_size.saturating_add(content.len() as u64);
            if final_size > MAX_SLOT_CONTENT_SIZE as u64 {
                return Err(format!(
                    "slot '{slot_name}' content size {final_size} exceeds 10485760 bytes"
                ));
            }
        }
        let write_dir = write_path.parent().unwrap_or(slot_dir.as_path());
        if let Err(e) = std::fs::create_dir_all(write_dir) {
            return Err(format!(
                "could not create slot directory {}: {e}",
                write_dir.display()
            ));
        }
        let write_result = if append {
            use std::io::Write as _;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&write_path)
                .and_then(|mut f| f.write_all(content).map(|_| ()))
        } else {
            std::fs::write(&write_path, content)
        };
        if let Err(e) = write_result {
            return Err(format!("could not write slot '{slot_name}': {e}"));
        }
        let absolute = write_path
            .canonicalize()
            .unwrap_or_else(|_| write_path.clone());
        slots.insert(slot_name.to_string(), absolute.clone());
        self.mark_workspace_dirty();
        let size = std::fs::metadata(&absolute).map(|m| m.len()).unwrap_or(0);
        match std::fs::read(&absolute) {
            Ok(value) => self.emit_pane_lifecycle(
                pane_id,
                PaneLifecycleEvent::SlotChanged {
                    name: slot_name.to_string(),
                    value,
                },
            ),
            Err(error) => log::error!(
                "pane_lifecycle: cannot read committed slot {}: {error}",
                absolute.display()
            ),
        }
        self.complete_slot_waits(pane_id, slot_name);
        Ok((absolute, size))
    }
}
