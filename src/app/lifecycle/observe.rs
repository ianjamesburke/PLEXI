//! Reading a pane (capture, status, screenshot, state) and acting on app panes.

use crate::app::PlexiApp;
use crate::rpc::write_json_response;
use crate::rpc::write_response;

fn terminal_capture(
    pane: &crate::host::pane::Pane,
    pane_id: u64,
    lines: usize,
    full_output: bool,
    from_cursor: Option<u64>,
) -> serde_json::Value {
    let Some(term) = pane.as_terminal() else {
        log::warn!("pane_ipc: capture_pane: pane_id={pane_id} is not a terminal pane");
        return serde_json::json!({"error": format!("pane {pane_id} is not a terminal pane")});
    };
    if let Some(banner) = term.standby_banner() {
        let mut captured_lines = vec![banner];
        if let Some(tail) = term
            .tail_preview
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            captured_lines.extend(tail.lines().map(ToString::to_string));
        }
        serde_json::json!({
            "lines": captured_lines,
            "cursor": 0,
            "missed": false,
            "standby": true,
            "tail_preview": term.tail_preview,
        })
    } else if let Some(cursor) = from_cursor {
        let (mut captured_lines, new_cursor, missed) = term.backend.capture_lines_since(cursor);
        if !full_output {
            let trimmed = captured_lines
                .iter()
                .rposition(|l| !l.trim().is_empty())
                .map(|pos| pos + 1)
                .unwrap_or(0);
            captured_lines.truncate(trimmed);
        }
        log::info!(
            "pane_ipc: capture_pane: cursor={cursor} new_cursor={new_cursor} missed={missed} lines={}",
            captured_lines.len()
        );
        serde_json::json!({
            "lines": captured_lines,
            "cursor": new_cursor,
            "missed": missed,
            "standby": false,
            "tail_preview": term.tail_preview,
        })
    } else {
        let (mut captured, lw) = term.backend.capture_lines_with_cursor(lines);
        if !full_output {
            let trimmed = captured
                .iter()
                .rposition(|l| !l.trim().is_empty())
                .map(|pos| pos + 1)
                .unwrap_or(0);
            captured.truncate(trimmed);
            log::info!(
                "pane_ipc: capture_pane: stripped trailing empty lines, result len={}",
                captured.len()
            );
        }
        if term
            .agent
            .as_ref()
            .is_some_and(|a| a.state == plexi_protocol::AgentState::Interrupted)
        {
            if let Some(tail) = term
                .tail_preview
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                let first_tail_line = tail.lines().next().unwrap_or("");
                if !first_tail_line.is_empty()
                    && !captured.iter().any(|l| l.contains(first_tail_line))
                {
                    let mut with_tail: Vec<String> =
                        tail.lines().map(ToString::to_string).collect();
                    with_tail.extend(captured);
                    captured = with_tail;
                }
            }
        }
        log::info!(
            "pane_ipc: capture_pane: lines={} cursor={lw}",
            captured.len()
        );
        serde_json::json!({
            "lines": captured,
            "cursor": lw,
            "missed": false,
            "standby": false,
            "tail_preview": term.tail_preview,
        })
    }
}

impl PlexiApp {
    pub(super) fn handle_observe_request(
        &mut self,
        origin: crate::broker::caller::RequestOrigin,
        cmd: &plexi_protocol::HostRequest,
    ) {
        match cmd {
            plexi_protocol::HostRequest::CapturePane {
                pane_id,
                lines,
                response_file,
                full_output,
                from_cursor,
            } => {
                log::info!(
                    "pane_ipc: kind=capture_pane pane_id={pane_id} lines={lines} full_output={full_output} from_cursor={from_cursor:?} response_file={:?}",
                    response_file
                );
                let pane = self.windows.iter().find_map(|win| win.panes.get(pane_id));
                let capture = match (pane, self.pane_read_wall(&origin, *pane_id, "capture")) {
                    (_, Err(error)) => serde_json::json!({"error": error}),
                    (Some(pane), Ok(())) => {
                        terminal_capture(pane, *pane_id, *lines, *full_output, *from_cursor)
                    }
                    (None, Ok(())) => {
                        log::warn!("pane_ipc: capture_pane: pane_id={pane_id} not found");
                        serde_json::json!({"error": format!("pane {pane_id} not found")})
                    }
                };
                write_json_response(response_file, capture);
            }
            plexi_protocol::HostRequest::PaneStatus {
                pane_id,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=pane_status pane_id={pane_id} response_file={response_file:?}"
                );
                let result = self
                    .pane_read_wall(&origin, *pane_id, "status")
                    .and_then(|()| {
                        self.windows
                            .iter()
                            .find_map(|window| window.panes.get(pane_id))
                            .ok_or_else(|| format!("pane {pane_id} not found"))
                    })
                    .and_then(|pane| {
                        let terminal = pane
                            .as_terminal()
                            .ok_or_else(|| format!("pane {pane_id} is not a terminal pane"))?;
                        let captured = terminal
                            .backend
                            .capture_lines(crate::app::pane_status::capture_depth());
                        let agent = pane.effective_agent();
                        let mut status =
                            crate::app::pane_status::composite_status(agent.as_ref(), &captured);
                        crate::app::pane_status::apply_program_status(
                            &mut status,
                            &terminal
                                .program_status
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()),
                        );
                        // The program cannot say it is waiting; the host can.
                        if terminal.waits() {
                            status["verdict"] = "blocked".into();
                        }
                        status["heartbeat"] = self.pane_heartbeat_json(*pane_id);
                        Ok(status)
                    });
                let json = match result {
                    Ok(status) => {
                        log::info!(
                            "pane_ipc: pane_status: pane_id={pane_id} verdict={} confidence={}",
                            status["verdict"],
                            status["confidence"]
                        );
                        status
                    }
                    Err(error) => {
                        log::warn!("pane_ipc: pane_status: {error}");
                        serde_json::json!({"error": error})
                    }
                };
                write_json_response(response_file, json);
            }
            plexi_protocol::HostRequest::Screenshot {
                pane_id,
                output_path,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=screenshot pane_id={pane_id:?} output_path={output_path}"
                );
                // Validate a pane target up front so the CLI fails fast on a
                // bad id; the rect itself is resolved at capture time.
                let unknown_pane =
                    pane_id.is_some_and(|id| self.find_pane_in_any_window(id).is_none());
                if unknown_pane {
                    let response = serde_json::json!({
                        "error": format!("pane {} not found", pane_id.unwrap_or_default())
                    });
                    write_json_response(response_file, response);
                } else {
                    self.pending_screenshots
                        .push(crate::app::screenshot::PendingScreenshot {
                            pane_id: *pane_id,
                            output_path: output_path.clone(),
                            response_file: response_file.clone(),
                            capture_requested_at: None,
                            initial_ui_frame: self
                                .frame_tick
                                .load(std::sync::atomic::Ordering::Relaxed),
                            expires_at: std::time::Instant::now()
                                + crate::app::screenshot::SCREENSHOT_DEADLINE,
                        });
                    self.ctx.request_repaint_of(egui::ViewportId::ROOT);
                }
            }
            plexi_protocol::HostRequest::HostKey { key, response_file } => {
                log::info!(
                    "pane_ipc: kind=host_key key={key:?} key_chars={}",
                    key.chars().count()
                );
                match crate::app::key_str_to_egui_raw_input(key) {
                    Some(raw) => {
                        // Queued for `raw_input_hook`, which marks its pass
                        // synthetic with no pane authority, and which a hidden
                        // window also reaches. It replies once a pass takes
                        // the key, or with an error at its deadline (stint 1573).
                        self.queue_host_key(key, raw, response_file);
                    }
                    None => {
                        let error = format!("key {key:?} does not map to a host key event");
                        log::warn!("pane_ipc: host_key: {error}");
                        write_json_response(response_file, serde_json::json!({"error": error}));
                    }
                }
            }
            plexi_protocol::HostRequest::GetPaneState {
                pane_id,
                response_file,
                stale_after_secs,
                capture_lines,
            } => {
                log::info!(
                    "pane_ipc: kind=get_pane_state pane_id={pane_id} response_file={response_file:?} stale_after_secs={stale_after_secs:?} capture_lines={capture_lines:?}"
                );
                // Where the pane sits on screen: builtin node bounds are
                // absolute, and `pane click <x> <y>` takes pane-relative points.
                let pane_rect = self
                    .find_pane_in_any_window(*pane_id)
                    .and_then(|(win, tile)| self.windows[win].tree.tiles.rect(tile))
                    .map(|rect| [rect.min.x, rect.min.y, rect.max.x, rect.max.y]);
                // A hidden window renders no frame, so the queue is refreshed here.
                self.sync_attention_queue();
                self.refresh_agent_rollups();
                let wall = self.pane_read_wall(&origin, *pane_id, "state");
                let pane = self.windows.iter().find_map(|win| win.panes.get(pane_id));
                let json_str = match (wall, pane) {
                    (Err(error), _) => serde_json::json!({"error": error}).to_string(),
                    (Ok(()), None) => {
                        log::warn!("pane_ipc: get_pane_state: pane_id={pane_id} not found");
                        serde_json::json!({"error": format!("pane {pane_id} not found")})
                            .to_string()
                    }
                    (Ok(()), Some(pane)) => {
                        let liveness = crate::host::pane_liveness::compute(pane, *stale_after_secs);
                        let mut response = if let Some(view_pane) = pane.as_view() {
                            if matches!(
                                view_pane.runtime,
                                crate::host::pane::ViewRuntime::Builtin(_)
                            ) {
                                // Core pane inspection needs the rendered tree even when
                                // experimental eager accessibility capture is off. This
                                // enables internal capture, not the native OS adapter.
                                self.ctx.enable_accesskit();
                                self.ctx.request_repaint();
                            }
                            let frame = view_pane
                                .runtime
                                .frame_json()
                                .unwrap_or(serde_json::Value::Array(vec![]));
                            let semantic = view_pane.semantic_state();
                            let plugin_state = view_pane.runtime.semantic_details();
                            let (lifecycle, guest_error) = view_pane.runtime.lifecycle();
                            log::info!(
                                "pane_ipc: get_pane_state: pane_id={pane_id} lifecycle={lifecycle} runtime={} schema_version={} node_count={}",
                                view_pane.runtime.runtime_kind(),
                                semantic.schema_version,
                                semantic.nodes.len(),
                            );
                            serde_json::json!({
                                "pane_id": pane_id,
                                "type": "view",
                                "title": view_pane.name,
                                "manifest_id": view_pane.manifest_id,
                                "rect": pane_rect,
                                "lifecycle": lifecycle,
                                // The CLI transport envelope signals failure
                                // with a top-level `error` string. Guest-domain
                                // failure detail therefore lives one level down
                                // in a nested object, where no envelope check
                                // on top-level scalars can ever read it.
                                "failure": guest_error.map(|error| serde_json::json!({ "error": error })),
                                "frame": frame,
                                "semantic": semantic,
                                "app_state": plugin_state,
                                "waiting_on_you": self
                                    .attention_queue
                                    .approval_wait_for_pane(*pane_id)
                                    .map(|bar| {
                                        // The scopes and lifetimes the decision overlay shows (stint 2038).
                                        let mut wait = serde_json::to_value(&bar.ask)
                                            .ok()
                                            .filter(serde_json::Value::is_object)
                                            .unwrap_or_else(|| serde_json::json!({}));
                                        wait["id"] = bar.id.clone().into();
                                        wait["summary"] = bar.summary.clone().into();
                                        wait
                                    }),
                            })
                        } else if let Some(term) = pane.as_terminal() {
                            let title = term.name.clone().unwrap_or_else(|| "terminal".to_string());
                            serde_json::json!({
                                "pane_id": pane_id,
                                "type": "terminal",
                                "title": title,
                            })
                        } else {
                            serde_json::json!({
                                "pane_id": pane_id,
                                "type": "unknown",
                            })
                        };
                        // Every branch above carries the same liveness
                        // fields, merged in exactly once here — the only way
                        // to reach any of them is through this one call, so
                        // reading the claim without the observation (or vice
                        // versa) is not expressible. Every field `compute`
                        // returns is merged, so a new one cannot be dropped.
                        if let serde_json::Value::Object(fields) = liveness {
                            for (key, value) in fields {
                                response[key.as_str()] = value;
                            }
                        }
                        if let Some(rollup) =
                            pane.as_terminal().and_then(|t| t.child_rollup.as_ref())
                        {
                            response["rollup"] = serde_json::json!(rollup);
                        }
                        if let Some(lines) = capture_lines {
                            response["capture"] =
                                terminal_capture(pane, *pane_id, *lines, false, None);
                        }
                        response.to_string()
                    }
                };
                write_response(response_file, json_str.as_bytes());
            }
            plexi_protocol::HostRequest::SendPaneAction {
                pane_id,
                action,
                args,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=send_pane_action pane_id={pane_id} action={action:?} argc={}",
                    args.len()
                );
                let approval_verb = crate::app::plugin_call::is_approval_action(action);
                if approval_verb
                    && self.refuse_synthetic_approval(
                        &origin,
                        *pane_id,
                        None,
                        None,
                        response_file.as_deref(),
                    )
                {
                    // The surface itself refused.
                } else if approval_verb {
                    self.deny_synthetic_decision(&origin, *pane_id, None, response_file.as_deref());
                } else {
                    let result = match self
                        .windows
                        .iter_mut()
                        .find_map(|win| win.panes.get_mut(pane_id))
                    {
                        None => {
                            log::warn!("pane_ipc: send_pane_action: pane_id={pane_id} not found");
                            Err(format!("pane {pane_id} not found"))
                        }
                        Some(pane) => {
                            if let Some(view_pane) = pane.as_view_mut() {
                                view_pane
                                    .runtime
                                    .send_plugin_action(action.clone(), args.clone())
                            } else {
                                log::warn!(
                                "pane_ipc: send_pane_action: pane_id={pane_id} is not a view pane"
                            );
                                Err(format!("pane {pane_id} is not a view pane"))
                            }
                        }
                    };
                    if let Some(rf) = response_file {
                        let json = match &result {
                            Ok(()) => serde_json::json!({"ok": true}).to_string(),
                            Err(msg) => serde_json::json!({"error": msg}).to_string(),
                        };
                        write_response(rf, json.as_bytes());
                    }
                }
            }
            plexi_protocol::HostRequest::CallPluginTool {
                plugin_id,
                tool,
                input_json,
                call_credential,
                target_pane_id,
                response_file,
                wait_approved,
            } => {
                self.call_plugin_tool(
                    plugin_id.clone(),
                    tool.clone(),
                    input_json.clone(),
                    &origin,
                    call_credential.clone(),
                    *target_pane_id,
                    response_file.clone(),
                    *wait_approved,
                );
            }
            plexi_protocol::HostRequest::ListPluginTools {
                plugin_id,
                context_id,
                response_file,
            } => {
                self.list_plugin_tools(plugin_id.as_deref(), *context_id, &origin, response_file);
            }
            _ => log::error!("pane_ipc: handle_observe_request: misrouted request, dropping"),
        }
    }
}
