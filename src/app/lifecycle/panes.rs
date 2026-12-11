//! Pane queries, layout, focus, close and spawn requests.

use super::slots::pane_slots_json;
use crate::app::PlexiApp;
use crate::rpc::write_json_response;
use crate::rpc::write_response;

impl PlexiApp {
    pub(super) fn handle_pane_request(
        &mut self,
        origin: crate::broker::caller::RequestOrigin,
        cmd: &plexi_protocol::HostRequest,
    ) {
        match cmd {
            plexi_protocol::HostRequest::SetPaneTitle { pane_id, name } => {
                log::info!("pane_ipc: kind=set_pane_title pane_id={pane_id}");
                let mut found = false;
                for win in &mut self.windows {
                    if let Some(pane) = win.panes.get_mut(pane_id) {
                        if let Some(t) = pane.as_terminal_mut() {
                            t.name_locked = !name.is_empty();
                            t.name = if name.is_empty() {
                                None
                            } else {
                                Some(name.clone())
                            };
                            found = true;
                            break;
                        } else if let Some(a) = pane.as_view_mut() {
                            a.runtime.on_pane_renamed(name);
                            a.name = if name.is_empty() {
                                a.runtime.display_name()
                            } else {
                                name.clone()
                            };
                            log::info!(
                                "pane_ipc: set_pane_title: view pane {pane_id} named {:?}",
                                a.name
                            );
                            found = true;
                            break;
                        }
                    }
                }
                if found {
                    let context_root = self
                        .origin_for_pane(*pane_id)
                        .map(|origin| origin.context_root);
                    crate::host::event_log::emit_scoped(
                        crate::host::event_log::HostEvent::PaneRenamed {
                            pane_id: *pane_id,
                            name: name.clone(),
                            timestamp: crate::host::event_log::now_timestamp(),
                        },
                        context_root.as_deref(),
                    );
                }
                if !found {
                    log::warn!("pane_ipc: set_pane_title: pane_id={pane_id} not found");
                }
            }
            plexi_protocol::HostRequest::ListPanes {
                response_file,
                context_id: filter_context_id,
            } => {
                log::info!(
                    "pane_ipc: kind=list_panes context_id={:?} response_file={:?}",
                    filter_context_id,
                    response_file
                );
                let active_win = self.active_window;
                let mut entries: Vec<serde_json::Value> = Vec::new();
                for (win_idx, win) in self.windows.iter().enumerate() {
                    if let Some(cid) = filter_context_id {
                        if win.context_id != *cid {
                            continue;
                        }
                    }
                    let focused_pane_id = win
                        .focused_pane
                        .and_then(|t| win.tree.tiles.get(t))
                        .and_then(|tile| {
                            if let egui_tiles::Tile::Pane(id) = tile {
                                Some(*id)
                            } else {
                                None
                            }
                        });
                    let context_name = self
                        .router
                        .iter()
                        .find(|ctx| ctx.context_id == win.context_id)
                        .map(|ctx| ctx.name.to_string())
                        .unwrap_or_default();
                    let mut ordered: Vec<_> = win.panes.iter().collect();
                    ordered.sort_by_key(|(pane_id, _)| **pane_id);
                    for (pane_id, pane) in ordered {
                        // Only emit panes that have a corresponding tile in the tree.
                        // win.panes and the tile tree can desync (e.g. from corrupted
                        // restore state); omitting orphaned entries ensures every id
                        // returned here is navigable via pane_focus. (#996)
                        if win.tree.tiles.find_pane(pane_id).is_none() {
                            log::warn!(
                                "pane_list: pane_id={pane_id} in win.panes but absent \
                                 from tile tree — skipping (desync)"
                            );
                            continue;
                        }
                        let (pane_type, title, cwd) = match pane {
                            crate::host::pane::Pane::Terminal(t) => {
                                let name = t
                                    .name
                                    .clone()
                                    .or_else(|| t.agent_role.clone())
                                    .unwrap_or_else(|| "terminal".to_string());
                                let cwd = t
                                    .standby_cwd
                                    .as_ref()
                                    .map(|p| p.to_string_lossy().into_owned())
                                    .or_else(|| {
                                        crate::host::shell::get_pid_cwd(t.backend.child_pid())
                                            .map(|p| p.to_string_lossy().into_owned())
                                    })
                                    .or_else(|| {
                                        self.pane_worktrees
                                            .get(pane_id)
                                            .map(|wt| wt.path.to_string_lossy().into_owned())
                                    })
                                    .or_else(|| {
                                        t.initial_cwd
                                            .as_ref()
                                            .map(|p| p.to_string_lossy().into_owned())
                                    });
                                ("terminal", name, cwd)
                            }
                            crate::host::pane::Pane::View(a) => {
                                let cwd = Some(a.workspace_root.to_string_lossy().into_owned());
                                ("view", a.name.clone(), cwd)
                            }
                            crate::host::pane::Pane::Portal(p) => {
                                ("portal", format!("portal:{}", p.target_context_id), None)
                            }
                        };
                        let focused = win_idx == active_win && focused_pane_id == Some(*pane_id);
                        let mut entry = serde_json::json!({
                            "id": pane_id,
                            "type": pane_type,
                            "title": title,
                            "focused": focused,
                            "context_id": win.context_id,
                            "context_name": context_name,
                            "window_id": win.window_id,
                            "cwd": cwd,
                            "agent": pane.effective_agent(),
                            "slots": pane_slots_json(pane),
                            "heartbeat": self.pane_heartbeat_json(*pane_id),
                        });
                        if let crate::host::pane::Pane::Terminal(t) = pane {
                            entry["name"] =
                                serde_json::json!(t.name.clone().or_else(|| t.agent_role.clone()));
                            entry["pty_title"] = serde_json::json!(t.pty_title);
                            entry["parent_pane_id"] = serde_json::json!(t.parent_pane_id);
                            entry["spawned_by"] =
                                serde_json::json!(t.spawned_by.as_deref().unwrap_or("human"));
                            entry["pending_child_results_count"] =
                                serde_json::json!(t.pending_child_results.len());
                            entry["pending_child_results"] =
                                serde_json::json!(t.pending_child_results);
                            entry["agent_harness"] = serde_json::json!(t.agent_harness);
                            entry["agent_session_id"] = serde_json::json!(t.agent_session_id);
                            entry["agent_role"] = serde_json::json!(t.agent_role);
                            entry["resume_command"] = serde_json::json!(t.resume_command());
                            entry["standby"] = serde_json::json!(t.is_standby());
                            entry["standby_banner"] = serde_json::json!(t.standby_banner());
                            entry["last_resumed_command"] =
                                serde_json::json!(t.last_resumed_command);
                            entry["agent_completed"] = serde_json::json!(t.agent_completed);
                            entry["agent_session"] =
                                serde_json::json!(t.build_saved_agent_session());
                            entry["exited"] = serde_json::json!(t.exited);
                            entry["exit_status"] = serde_json::json!(t.exit_status);
                        } else {
                            entry["parent_pane_id"] = serde_json::Value::Null;
                            entry["spawned_by"] = serde_json::json!("human");
                        }
                        if let Some(wt) = self.pane_worktrees.get(pane_id) {
                            entry["worktree"] = serde_json::json!({
                                "branch": wt.branch,
                                "path": wt.path,
                                "repo_root": wt.repo_root,
                            });
                        }
                        entries.push(entry);
                    }
                }
                let json_str = serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
                write_response(response_file, json_str.as_bytes());
            }
            plexi_protocol::HostRequest::ListContexts { response_file } => {
                log::info!(
                    "pane_ipc: kind=list_contexts response_file={:?}",
                    response_file
                );
                let active_ctx_id = self.router.active().context_id;
                let assistant_context = origin
                    .socket_caller()
                    .and_then(|caller| self.assistant_socket_pane(caller))
                    .map(|pane| pane.context_id);
                let entries: Vec<serde_json::Value> = self
                    .router
                    .iter()
                    .filter(|ctx| assistant_context.is_none_or(|id| ctx.context_id == id))
                    .map(|ctx| {
                        serde_json::json!({
                            "context_id": ctx.context_id,
                            "name": ctx.name,
                            "root": ctx.root.to_string_lossy(),
                            "description": ctx.description,
                            "parent_id": ctx.parent_id,
                            "depth": ctx.depth,
                            "is_active": ctx.context_id == active_ctx_id,
                        })
                    })
                    .collect();
                let json_str = serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
                write_response(response_file, json_str.as_bytes());
            }
            plexi_protocol::HostRequest::GetPaneInfo {
                pane_id,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=get_pane_info pane_id={pane_id} response_file={:?}",
                    response_file
                );
                let active_win = self.active_window;
                let mut found = false;
                'outer: for (win_idx, win) in self.windows.iter().enumerate() {
                    let focused_pane_id = win
                        .focused_pane
                        .and_then(|t| win.tree.tiles.get(t))
                        .and_then(|tile| {
                            if let egui_tiles::Tile::Pane(id) = tile {
                                Some(*id)
                            } else {
                                None
                            }
                        });
                    if let Some(pane) = win.panes.get(pane_id) {
                        let focused = win_idx == active_win && focused_pane_id == Some(*pane_id);
                        let agent = pane.effective_agent();
                        let mut info = match pane {
                            crate::host::pane::Pane::Terminal(t) => {
                                let cwd = t
                                    .standby_cwd
                                    .as_ref()
                                    .map(|p| p.to_string_lossy().into_owned())
                                    .or_else(|| {
                                        crate::host::shell::get_pid_cwd(t.backend.child_pid())
                                            .map(|p| p.to_string_lossy().into_owned())
                                    })
                                    .or_else(|| {
                                        self.pane_worktrees
                                            .get(pane_id)
                                            .map(|wt| wt.path.to_string_lossy().into_owned())
                                    })
                                    .or_else(|| {
                                        t.initial_cwd
                                            .as_ref()
                                            .map(|p| p.to_string_lossy().into_owned())
                                    });
                                let mut obj = serde_json::json!({
                                    "id": pane_id,
                                    "type": "terminal",
                                    "title": t.name.clone().or_else(|| t.agent_role.clone()).unwrap_or_else(|| "terminal".to_string()),
                                    "name": t.name.clone().or_else(|| t.agent_role.clone()),
                                    "pty_title": t.pty_title,
                                    "focused": focused,
                                    "context_id": win.context_id,
                                    "context_name": self.context_name_for(win.context_id),
                                    "context_description": self.context_description_for(win.context_id),
                                    "window_id": win.window_id,
                                    "cwd": cwd,
                                    "agent": agent,
                                    "parent_pane_id": t.parent_pane_id,
                                    "spawned_by": t.spawned_by.as_deref().unwrap_or("human"),
                                    "pending_child_results_count": t.pending_child_results.len(),
                                    "pending_child_results": t.pending_child_results,
                                    "delivered_child_batches": self.delivered_child_batches.get(pane_id).cloned().unwrap_or_default(),
                                    "agent_harness": t.agent_harness,
                                    "agent_session_id": t.agent_session_id,
                                    "agent_role": t.agent_role,
                                    "resume_command": t.resume_command(),
                                    "standby": t.is_standby(),
                                    "standby_banner": t.standby_banner(),
                                    "last_resumed_command": t.last_resumed_command,
                                    "agent_completed": t.agent_completed,
                                    "agent_session": t.build_saved_agent_session(),
                                    "exited": t.exited,
                                    "exit_status": t.exit_status,
                                    "slots": pane_slots_json(pane),
                                    "heartbeat": self.pane_heartbeat_json(*pane_id),
                                });
                                if let Some(wt) = self.pane_worktrees.get(pane_id) {
                                    obj["worktree"] = serde_json::json!({
                                        "branch": wt.branch,
                                        "path": wt.path,
                                        "repo_root": wt.repo_root,
                                    });
                                }
                                if let Some(schema) = self
                                    .pane_results
                                    .get(pane_id)
                                    .and_then(|s| s.schema.as_ref())
                                {
                                    obj["result_schema"] = schema.clone();
                                }
                                obj
                            }
                            crate::host::pane::Pane::View(a) => {
                                serde_json::json!({
                                    "id": pane_id,
                                    "type": "view",
                                    "title": a.name.clone(),
                                    "focused": focused,
                                    "context_id": win.context_id,
                                    "context_name": self.context_name_for(win.context_id),
                                    "context_description": self.context_description_for(win.context_id),
                                    "window_id": win.window_id,
                                    "cwd": a.workspace_root.to_string_lossy().as_ref(),
                                    "manifest_id": a.manifest_id.clone(),
                                    "agent": agent,
                                    "slots": pane_slots_json(pane),
                                    "heartbeat": self.pane_heartbeat_json(*pane_id),
                                })
                            }
                            crate::host::pane::Pane::Portal(p) => {
                                serde_json::json!({
                                    "id": pane_id,
                                    "type": "portal",
                                    "context_id": p.target_context_id,
                                    "focused": focused,
                                })
                            }
                        };
                        info["context_root"] =
                            serde_json::json!(self.context_root_for(win.context_id));
                        let json_str =
                            serde_json::to_string(&info).unwrap_or_else(|_| "{}".to_string());
                        write_response(response_file, json_str.as_bytes());
                        found = true;
                        break 'outer;
                    }
                }
                if !found {
                    log::warn!("pane_ipc: get_pane_info: pane_id={pane_id} not found");
                    let json_str = format!("{{\"error\":\"pane {pane_id} not found\"}}");
                    write_response(response_file, json_str.as_bytes());
                }
            }
            plexi_protocol::HostRequest::GetPreviousPaneInfo {
                response_file,
                steps,
            } => {
                let steps = (*steps).max(1);
                log::info!(
                    "pane_ipc: kind=get_previous_pane_info steps={steps} response_file={:?}",
                    response_file
                );
                let mut hits: u64 = 0;
                let mut result_json: Option<String> = None;
                'prev_outer: for (window_id, tile_id) in self.pane_focus_history.iter().rev() {
                    if let Some(win) = self.windows.iter().find(|w| w.window_id == *window_id) {
                        if let Some(egui_tiles::Tile::Pane(pane_id)) = win.tree.tiles.get(*tile_id)
                        {
                            if let Some(pane) = win.panes.get(pane_id) {
                                hits += 1;
                                if hits < steps {
                                    continue 'prev_outer;
                                }
                                let info = match pane {
                                    crate::host::pane::Pane::Terminal(t) => {
                                        let cwd =
                                            crate::host::shell::get_pid_cwd(t.backend.child_pid())
                                                .map(|p| p.to_string_lossy().into_owned());
                                        serde_json::json!({
                                            "id": pane_id,
                                            "type": "terminal",
                                            "title": t.name.clone().unwrap_or_else(|| "terminal".to_string()),
                                            "focused": false,
                                            "context_id": win.context_id,
                                            "window_id": win.window_id,
                                            "cwd": cwd,
                                            "slots": pane_slots_json(pane),
                                        })
                                    }
                                    crate::host::pane::Pane::View(a) => {
                                        serde_json::json!({
                                            "id": pane_id,
                                            "type": "view",
                                            "title": a.name.clone(),
                                            "focused": false,
                                            "context_id": win.context_id,
                                            "window_id": win.window_id,
                                            "cwd": a.workspace_root.to_string_lossy().as_ref(),
                                            "manifest_id": a.manifest_id.clone(),
                                            "slots": pane_slots_json(pane),
                                        })
                                    }
                                    crate::host::pane::Pane::Portal(p) => {
                                        serde_json::json!({
                                            "id": pane_id,
                                            "type": "portal",
                                            "context_id": p.target_context_id,
                                            "focused": false,
                                        })
                                    }
                                };
                                result_json = Some(
                                    serde_json::to_string(&info)
                                        .unwrap_or_else(|_| "{}".to_string()),
                                );
                                break 'prev_outer;
                            }
                        }
                    }
                }
                let json_str = match result_json {
                    Some(j) => j,
                    None => {
                        log::warn!(
                            "pane_ipc: get_previous_pane_info: fewer than {steps} valid panes in history (found {hits})"
                        );
                        format!(
                            "{{\"error\":\"not enough pane history (requested step {steps}, found {hits} valid entries)\"}}"
                        )
                    }
                };
                write_response(response_file, json_str.as_bytes());
            }
            plexi_protocol::HostRequest::PaneZoom {
                pane_id,
                response_file,
            } => {
                if self.fleet_focused_pane() == Some(*pane_id) || self.pane_navigate(*pane_id) {
                    self.toggle_pane_zoom();
                    write_json_response(response_file, serde_json::json!({"ok":true}));
                } else {
                    write_json_response(
                        response_file,
                        serde_json::json!({"error":format!("pane {pane_id} not found")}),
                    );
                }
            }
            plexi_protocol::HostRequest::PaneSwap {
                pane_id,
                direction,
                response_file,
            } => {
                use crate::host::keys::Direction;
                let dir = match direction.as_str() {
                    "left" => Some(Direction::Left),
                    "right" => Some(Direction::Right),
                    "up" => Some(Direction::Up),
                    "down" => Some(Direction::Down),
                    _ => None,
                };
                if let Some(dir) = dir {
                    if self.pane_navigate(*pane_id) {
                        self.swap_pane_action(dir);
                        write_json_response(response_file, serde_json::json!({"ok":true}));
                    } else {
                        write_json_response(
                            response_file,
                            serde_json::json!({"error":format!("pane {pane_id} not found")}),
                        );
                    }
                } else {
                    write_json_response(
                        response_file,
                        serde_json::json!({"error":"direction must be left, right, up, or down"}),
                    );
                }
            }
            plexi_protocol::HostRequest::WorkspaceSnapshot { response_file } => {
                let context_id = self.router.active().context_id;
                // Focus and visibility can change while the host is occluded. Refresh
                // the snapshot from the last rendered tile rects without waiting for UI.
                let window = &self.windows[self.active_window];
                if window
                    .tree
                    .root()
                    .and_then(|root| window.tree.tiles.rect(root))
                    .is_some()
                {
                    self.ensure_authoritative_strip(context_id);
                    let layout = self.active_strip_layout();
                    self.publish_strip_layout(context_id, layout);
                }
                let owner = match self.input_owner(&self.ctx) {
                    crate::app::input_owner::InputOwner::Pane(pane_id) => {
                        serde_json::json!({"kind":"pane", "pane_id":pane_id})
                    }
                    crate::app::input_owner::InputOwner::Overlay(_) => {
                        serde_json::json!({"kind":"overlay"})
                    }
                    crate::app::input_owner::InputOwner::OsUnfocused => {
                        serde_json::json!({"kind":"os_unfocused"})
                    }
                    crate::app::input_owner::InputOwner::Nobody => {
                        serde_json::json!({"kind":"nobody"})
                    }
                };
                let reply = if let Some(snapshot) = self.published_strips.snapshot(context_id) {
                    let columns: Vec<_> = snapshot
                        .strip
                        .columns
                        .iter()
                        .map(|column| {
                            serde_json::json!({
                                "column_id":column.id.0, "panes":column.panes, "width":column.width,
                                "height_shares":column.heights,
                            })
                        })
                        .collect();
                    let panes: Vec<_> = snapshot.strip.columns.iter().flat_map(|column| column.panes.iter().map(move |pane_id| (column.id, *pane_id))).map(|(column_id, pane_id)| {
                        let window_id = self.windows.iter().find(|window| window.panes.contains_key(&pane_id)).map(|window| window.window_id);
                        let geometry = snapshot.layout.pane(pane_id);
                        serde_json::json!({"pane_id":pane_id, "window_id":window_id,
                            "column_id":column_id.0, "visible":geometry.is_some_and(|pane| pane.is_visible),
                            "partially_visible":geometry.is_some_and(|pane| pane.is_partially_visible),
                            "fully_on_screen":geometry.is_some_and(|pane| pane.is_on_screen),
                            "bounds":geometry.map(|pane| serde_json::json!({"min":[pane.outer_rect.min.x, pane.outer_rect.min.y], "max":[pane.outer_rect.max.x, pane.outer_rect.max.y]})),
                            "clip_bounds":geometry.filter(|pane| pane.is_visible).map(|pane| serde_json::json!({"min":[pane.clip_rect.min.x, pane.clip_rect.min.y], "max":[pane.clip_rect.max.x, pane.clip_rect.max.y]}))})
                    }).collect();
                    serde_json::json!({"context_id":context_id, "geometry_generation":snapshot.generation,
                        "scroll_offset_px":snapshot.layout.scroll_offset_px, "focused_pane":snapshot.strip.focused_pane, "columns":columns,
                        "panes":panes, "input_owner":owner})
                } else {
                    serde_json::json!({"error":"workspace geometry is not available yet"})
                };
                log::info!(
                    "workspace_snapshot: context={context_id} available={}",
                    reply.get("error").is_none()
                );
                write_json_response(response_file, reply);
            }
            plexi_protocol::HostRequest::ShowHost { response_file } => {
                self.show_host_window(&self.ctx);
                log::info!("host_startup: handled show_host request: restored the running window");
                write_json_response(response_file, serde_json::json!({"ok": true}));
            }
            plexi_protocol::HostRequest::ReloadConfig { response_file } => {
                log::info!("config_reload: CLI requested reload");
                self.reload_config();
                write_json_response(response_file, serde_json::json!({"ok":true}));
            }
            plexi_protocol::HostRequest::FocusHistory {
                forward,
                response_file,
            } => {
                log::info!("focus_history: forward={forward}");
                if *forward {
                    self.step_focus_history_forward();
                } else {
                    self.step_focus_history_back();
                }
                write_json_response(response_file, serde_json::json!({"ok":true}));
            }
            plexi_protocol::HostRequest::FocusPane { pane_id } => {
                log::info!("pane_ipc: kind=focus_pane pane_id={pane_id}");
                if !self.pane_navigate(*pane_id) {
                    log::warn!("pane_ipc: focus_pane: pane_id={pane_id} not found");
                }
            }
            plexi_protocol::HostRequest::ClosePane {
                pane_id,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=close_pane pane_id={pane_id} response_file={response_file:?}"
                );
                let exists = self.windows.iter().any(|w| w.panes.contains_key(pane_id));
                if !exists {
                    log::warn!("pane_ipc: close_pane: pane_id={pane_id} not found");
                    if let Some(rf) = response_file {
                        write_json_response(
                            rf,
                            serde_json::json!({ "error": format!("pane {pane_id} not found") }),
                        );
                    }
                } else {
                    let wt_report = self.reclaim_pane_worktree(*pane_id);
                    if let Some(rf) = response_file {
                        let mut reply = serde_json::json!({
                            "ok": true,
                            "pane_id": pane_id,
                        });
                        if let Some(report) = &wt_report {
                            reply["worktree"] =
                                serde_json::to_value(report).unwrap_or(serde_json::Value::Null);
                        }
                        write_json_response(rf, reply);
                    }
                    self.close_pane_by_id(*pane_id);
                }
            }
            plexi_protocol::HostRequest::SpawnPane { response_file, .. } => {
                let spec = match crate::app::launch_spec::PaneLaunchSpec::from_spawn_pane(
                    cmd,
                    origin.clone(),
                ) {
                    Ok(spec) => spec,
                    Err(msg) => {
                        log::warn!("pane_ipc: spawn_pane rejected: {msg}");
                        if let Some(rf) = response_file {
                            write_json_response(rf, serde_json::json!({ "error": msg }));
                        }
                        return;
                    }
                };
                log::info!(
                    "pane_ipc: kind=spawn_pane target={} layout={:?} argc={} ephemeral={} no_focus={} from_pane_id={:?} cwd={:?} worktree={:?} workspace_root={:?} response_file={:?}",
                    spec.target_for_log(),
                    spec.layout,
                    spec.args.len(),
                    spec.ephemeral,
                    spec.no_focus,
                    spec.from_pane_id,
                    spec.cwd,
                    spec.worktree,
                    spec.workspace_root,
                    spec.response_file
                );
                if matches!(
                    spec.target,
                    crate::app::launch_spec::PaneLaunchTarget::Terminal
                ) {
                    self.launch_terminal_spec(&spec);
                    return;
                }
                // App and path launches pass the same source resolution as a
                // terminal: an unverified socket peer is refused (stint 1632).
                if let Err(error) = self.resolve_launch_source(&spec.origin, spec.from_pane_id) {
                    log::warn!("pane_ipc: spawn_pane rejected: {error}");
                    if let Some(rf) = response_file {
                        write_json_response(rf, serde_json::json!({ "error": error }));
                    }
                    return;
                }
                let mut response_pane_id = self.host.next_pane_id();

                let active = self.active_window;
                let mut cwd_override = spec.cwd.clone();
                let mut file_browser_follow_caller = false;
                // Snapshot Explorer's caller directory before any focus redirect.
                // An explicit --cwd retains precedence; other plugin policies are unchanged.
                if cwd_override.is_none()
                    && matches!(&spec.target, crate::app::launch_spec::PaneLaunchTarget::PluginId(id) if id == "file_browser")
                {
                    if let Some(caller) = spec.from_pane_id {
                        if let Some((window, _)) = self.find_pane_in_any_window(caller) {
                            file_browser_follow_caller = self.windows[window]
                                .panes
                                .get(&caller)
                                .is_some_and(|pane| pane.as_terminal().is_some());
                            cwd_override = Some(self.file_browser_start_directory(
                                Some(caller),
                                self.windows[window].context_id,
                            ));
                        }
                    }
                }

                let mut launch_result: Result<(), String> = Ok(());
                if let crate::app::launch_spec::PaneLaunchTarget::Path(app_path) = &spec.target {
                    let (target_win, orig_focused_in_target) =
                        self.redirect_focus_to_spawn_origin(spec.from_pane_id, "path", active);
                    // A raw `.wasm` with unreviewed imports queues the host's
                    // review; the CLI no longer approves them (stint 1291).
                    launch_result = self
                        .launch_view_by_path_with_layout(
                            &app_path.to_string_lossy(),
                            spec.layout.clone(),
                            spec.workspace_root.clone(),
                            &spec.args,
                        )
                        .map(|pane_id| {
                            if let Some(pane_id) = pane_id {
                                response_pane_id = pane_id;
                            }
                        });
                    if spec.from_pane_id.is_some() {
                        self.active_window = active;
                        // Undo the temporary focus redirect when launch failed.
                        if launch_result.is_err() {
                            self.restore_window_focused_pane(target_win, orig_focused_in_target);
                        }
                    }
                    if spec.no_focus {
                        self.active_window = active;
                        self.restore_window_focused_pane(target_win, orig_focused_in_target);
                    }
                } else if let crate::app::launch_spec::PaneLaunchTarget::PluginId(type_id) =
                    &spec.target
                {
                    let target = (|| -> Result<usize, String> {
                        if let Some(id) = spec.target_context {
                            let idx = self.resolve_context_idx(Some(id), "app_open")?;
                            let context_id = self.router.get(idx).context_id;
                            if let Some(pane) = spec.from_pane_id {
                                let (win, _) = self
                                    .find_pane_in_any_window(pane)
                                    .ok_or_else(|| format!("pane {pane} not found"))?;
                                if self.windows[win].context_id != context_id {
                                    return Err(format!(
                                        "pane {pane} does not belong to context {id}"
                                    ));
                                }
                                return Ok(win);
                            }
                            let remembered = self.context_active_window.get(&context_id);
                            return self
                                .windows
                                .iter()
                                .position(|w| {
                                    w.context_id == context_id && Some(&w.window_id) == remembered
                                })
                                .or_else(|| {
                                    self.windows.iter().position(|w| w.context_id == context_id)
                                })
                                .ok_or_else(|| format!("context {id} has no window"));
                        }
                        match spec.from_pane_id {
                            Some(pane) => self
                                .find_pane_in_any_window(pane)
                                .map(|(win, _)| win)
                                .ok_or_else(|| format!("pane {pane} not found")),
                            None => Ok(active),
                        }
                    })();
                    let target_win = match target {
                        Ok(win) => win,
                        Err(error) => {
                            log::info!("app_open: rejected: {error}");
                            if let Some(file) = response_file {
                                write_json_response(file, serde_json::json!({"error":error}));
                            }
                            return;
                        }
                    };
                    let orig_focused_in_target = self.windows[target_win].focused_pane;
                    if let Some(pane) = spec.from_pane_id {
                        if let Some((_, tile)) = self.find_pane_in_any_window(pane) {
                            self.set_window_focused_pane(target_win, tile);
                        }
                    }
                    let target_context_id = self.windows[target_win].context_id;
                    log::info!("app_open: id={type_id} target_context={target_context_id} target_window={target_win}");
                    let placement = crate::pane_ops::cli_open_placement(
                        spec.layout.clone(),
                        self.registries
                            .view_for_context(target_context_id, &self.router)
                            .placement_for(type_id),
                    );
                    let launched = self.launch_view_by_id_with_layout_at(
                        crate::pane_ops::create::IdViewLaunchOptions {
                            target_win,
                            bypass_on_launch: false,
                            follow_file_browser_cwd: file_browser_follow_caller,
                        },
                        type_id,
                        Some(placement),
                        &spec.args,
                        cwd_override,
                    );
                    launch_result = launched.map(|existing_id| {
                        // A dedup focused a live instance; the response must
                        // report that pane, not the predicted id (#0336).
                        if let Some(existing_id) = existing_id {
                            response_pane_id = existing_id;
                        }
                    });
                    if spec.from_pane_id.is_some() {
                        self.active_window = active;
                        // Undo the temporary focus redirect when launch failed.
                        if launch_result.is_err() {
                            self.restore_window_focused_pane(target_win, orig_focused_in_target);
                        }
                    }
                    if spec.no_focus {
                        self.active_window = active;
                        self.restore_window_focused_pane(target_win, orig_focused_in_target);
                    }
                }
                if launch_result.is_ok() {
                    if let Some(ref schema) = spec.result_schema {
                        self.pane_results
                            .entry(response_pane_id)
                            .or_default()
                            .schema = Some(schema.clone());
                        log::info!(
                            "pane_result: registered schema at spawn for pane_id={response_pane_id}"
                        );
                    }
                }
                self.reply_spawn_pane(&spec, None, &launch_result.map(|()| response_pane_id));
            }
            _ => log::error!("pane_ipc: handle_pane_request: misrouted request, dropping"),
        }
    }
}
