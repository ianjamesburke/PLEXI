//! What the host does for each CLI request.

use super::PlexiApp;
use crate::host::keys::Direction;
use crate::host::pane::{Activity, Pane};
use crate::pane_ops::create::{LaunchCommand, SplitPlacement};
use crate::rpc::write_json_response;
use plexi_host_model::model::PaneId;
use plexi_protocol::HostRequest;
use serde_json::{json, Value};
use std::path::PathBuf;

fn answer(response_file: &Option<String>, reply: Value) {
    if let Some(file) = response_file {
        write_json_response(file, reply);
    }
}

fn ok_or_error(result: Result<(), String>) -> Value {
    match result {
        Ok(()) => json!({"ok": true}),
        Err(error) => json!({"error": error}),
    }
}

fn not_found(pane_id: PaneId) -> String {
    format!("pane {pane_id} not found")
}

fn trim_trailing_blank(lines: &mut Vec<String>) {
    let kept = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map_or(0, |last| last + 1);
    lines.truncate(kept);
}

fn capture(pane: &Pane, lines: usize, full_output: bool, from_cursor: Option<u64>) -> Value {
    let (mut captured, cursor, missed) = match from_cursor {
        Some(cursor) => pane.backend.capture_lines_since(cursor),
        None => {
            let (captured, cursor) = pane.backend.capture_lines_with_cursor(lines);
            (captured, cursor, false)
        }
    };
    if !full_output {
        trim_trailing_blank(&mut captured);
    }
    json!({"lines": captured, "cursor": cursor, "missed": missed})
}

/// What the host observes of a pane's process.
fn observed(pane: &Pane) -> Value {
    let shell = pane.backend.child_pid();
    let foreground = pane
        .backend
        .foreground_pid()
        .filter(|fg| *fg > 0 && *fg != shell as i32)
        .and_then(|fg| crate::host::shell::get_pid_name(fg as u32));
    json!({
        "activity": pane.activity.map_or(json!("idle"), |activity| json!(activity)),
        "foreground_command": foreground,
        "last_output_seconds_ago": pane.last_pty_output_at.map(|at| at.elapsed().as_secs()),
        "exited": pane.exited,
        "exit_status": pane.exit_status,
    })
}

/// Where a new pane goes, from a `SpawnPane` layout name.
enum Layout {
    Split { vertical: bool, first: bool },
    Tab,
    NewWindow,
}

impl Layout {
    fn parse(name: Option<&str>) -> Result<Self, String> {
        let split = |vertical, first| Ok(Self::Split { vertical, first });
        match name.unwrap_or("split_h") {
            "split_h" | "split_right" => split(true, false),
            "split_left" => split(true, true),
            "split_v" | "split_below" => split(false, false),
            "split_above" => split(false, true),
            "tab" => Ok(Self::Tab),
            "new_window" => Ok(Self::NewWindow),
            other => Err(format!("unknown layout {other:?}")),
        }
    }
}

impl PlexiApp {
    pub(crate) fn pane(&self, pane_id: PaneId) -> Option<&Pane> {
        self.windows.iter().find_map(|win| win.panes.get(&pane_id))
    }

    pub(crate) fn pane_mut(&mut self, pane_id: PaneId) -> Option<&mut Pane> {
        self.windows
            .iter_mut()
            .find_map(|win| win.panes.get_mut(&pane_id))
    }

    pub(crate) fn drain_requests(&mut self) {
        while let Ok(request) = self.pane_ipc_rx.try_recv() {
            self.handle_request(request);
        }
    }

    pub(crate) fn handle_request(&mut self, request: HostRequest) {
        match request {
            HostRequest::ShowHost { response_file } => {
                self.show_host_window();
                write_json_response(&response_file, json!({"ok": true}));
            }
            HostRequest::GetBuildInfo { response_file } => {
                write_json_response(&response_file, json!(crate::distribution::build_info()));
            }
            HostRequest::LogMarker {
                source,
                message,
                response_file,
            } => {
                let flat = |text: String| text.replace(['\n', '\r'], " ");
                log::info!("marker [{}] {}", flat(source), flat(message));
                answer(&response_file, json!({"ok": true}));
            }
            HostRequest::ReloadConfig { response_file } => {
                self.reload_config();
                write_json_response(&response_file, json!({"ok": true}));
            }
            HostRequest::WorkspaceSnapshot { response_file } => {
                let reply = self.workspace_snapshot();
                write_json_response(&response_file, reply);
            }
            HostRequest::Shutdown { response_file } => self.request_stop(response_file),
            HostRequest::ShutdownForRestart { response_file } => {
                self.queue_restart_shutdown(&response_file);
            }

            HostRequest::SpawnPane { .. } => self.handle_spawn(request),
            HostRequest::SetPaneTitle { pane_id, name } => match self.pane_mut(pane_id) {
                Some(pane) => {
                    pane.name_locked = !name.is_empty();
                    pane.name = Some(name).filter(|name| !name.is_empty());
                    self.mark_workspace_dirty();
                }
                None => log::warn!("pane_ipc: set_pane_title: {}", not_found(pane_id)),
            },
            HostRequest::ListPanes {
                response_file,
                context_id,
            } => {
                let mut panes: Vec<PaneId> = self
                    .windows
                    .iter()
                    .filter(|win| context_id.is_none_or(|id| win.context_id == id))
                    // A pane without a tile cannot be focused, so it is not
                    // listed as one that can (#996).
                    .flat_map(|win| {
                        win.panes
                            .keys()
                            .filter(|id| win.tree.tiles.find_pane(id).is_some())
                    })
                    .copied()
                    .collect();
                panes.sort_unstable();
                let panes: Vec<Value> = panes.iter().filter_map(|id| self.pane_info(*id)).collect();
                write_json_response(&response_file, json!(panes));
            }
            HostRequest::GetPaneInfo {
                pane_id,
                response_file,
            } => {
                let reply = self
                    .pane_info(pane_id)
                    .unwrap_or_else(|| json!({"error": not_found(pane_id)}));
                write_json_response(&response_file, reply);
            }
            HostRequest::GetPreviousPaneInfo {
                response_file,
                steps,
            } => {
                let steps = steps.max(1) as usize;
                let visited: Vec<PaneId> = self
                    .pane_focus_history
                    .iter()
                    .rev()
                    .filter_map(|(window_id, tile)| {
                        let win = self.windows.iter().find(|w| w.window_id == *window_id)?;
                        match win.tree.tiles.get(*tile)? {
                            egui_tiles::Tile::Pane(id) => Some(*id),
                            egui_tiles::Tile::Container(_) => None,
                        }
                    })
                    .collect();
                let reply = visited
                    .get(steps - 1)
                    .and_then(|id| self.pane_info(*id))
                    .unwrap_or_else(|| {
                        json!({"error": format!(
                            "not enough pane history (requested step {steps}, found {} valid entries)",
                            visited.len()
                        )})
                    });
                write_json_response(&response_file, reply);
            }
            HostRequest::PaneZoom {
                pane_id,
                response_file,
            } => {
                let result = self.focus_pane(pane_id).map(|()| self.toggle_pane_zoom());
                write_json_response(&response_file, ok_or_error(result));
            }
            HostRequest::PaneSwap {
                pane_id,
                direction,
                response_file,
            } => {
                let direction = match direction.as_str() {
                    "left" => Ok(Direction::Left),
                    "right" => Ok(Direction::Right),
                    "up" => Ok(Direction::Up),
                    "down" => Ok(Direction::Down),
                    _ => Err("direction must be left, right, up, or down".to_string()),
                };
                let result = direction.and_then(|direction| {
                    self.focus_pane(pane_id)?;
                    self.swap_pane_action(direction);
                    Ok(())
                });
                write_json_response(&response_file, ok_or_error(result));
            }
            HostRequest::FocusHistory {
                forward,
                response_file,
            } => {
                if forward {
                    self.step_focus_history_forward();
                } else {
                    self.step_focus_history_back();
                }
                write_json_response(&response_file, json!({"ok": true}));
            }
            HostRequest::FocusPane { pane_id } => {
                if let Err(error) = self.focus_pane(pane_id) {
                    log::warn!("pane_ipc: focus_pane: {error}");
                }
            }
            HostRequest::ClosePane {
                pane_id,
                response_file,
            } => {
                let reply = if self.pane(pane_id).is_some() {
                    self.close_pane_by_id(pane_id);
                    json!({"ok": true, "pane_id": pane_id})
                } else {
                    json!({"error": not_found(pane_id)})
                };
                answer(&response_file, reply);
            }

            HostRequest::SendToPane {
                pane_id,
                text,
                submit,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: send_to_pane pane_id={pane_id} chars={} submit={submit}",
                    text.chars().count()
                );
                let result = self.type_into_pane(pane_id, &text, submit);
                if submit && result.is_ok() {
                    self.register_submit(pane_id, response_file);
                } else {
                    answer(&response_file, ok_or_error(result));
                }
            }
            HostRequest::KeyPane {
                pane_id,
                key,
                response_file,
            } => {
                let result = super::key_str_to_pty_bytes(&key).and_then(|bytes| {
                    self.pane_mut(pane_id)
                        .ok_or_else(|| not_found(pane_id))
                        .map(|pane| pane.write(bytes))
                });
                answer(&response_file, ok_or_error(result));
            }

            HostRequest::CapturePane {
                pane_id,
                lines,
                response_file,
                full_output,
                from_cursor,
            } => {
                let reply = match self.pane(pane_id) {
                    Some(pane) => capture(pane, lines, full_output, from_cursor),
                    None => json!({"error": not_found(pane_id)}),
                };
                write_json_response(&response_file, reply);
            }
            HostRequest::PaneStatus {
                pane_id,
                response_file,
            } => {
                let reply = match self.pane(pane_id) {
                    Some(pane) => observed(pane),
                    None => json!({"error": not_found(pane_id)}),
                };
                write_json_response(&response_file, reply);
            }
            HostRequest::GetPaneState {
                pane_id,
                response_file,
                capture_lines,
            } => {
                let reply = match self.pane(pane_id) {
                    Some(pane) => {
                        let mut reply = json!({
                            "pane_id": pane_id,
                            "type": "terminal",
                            "title": pane.display_name(),
                            "rect": self
                                .find_pane_in_any_window(pane_id)
                                .and_then(|(win, tile)| self.windows[win].tree.tiles.rect(tile))
                                .map(|rect| [rect.min.x, rect.min.y, rect.max.x, rect.max.y]),
                            "observed_state": observed(pane),
                        });
                        if let Some(lines) = capture_lines {
                            reply["capture"] = capture(pane, lines, false, None);
                        }
                        reply
                    }
                    None => json!({"error": not_found(pane_id)}),
                };
                write_json_response(&response_file, reply);
            }
            HostRequest::Screenshot {
                pane_id,
                output_path,
                response_file,
            } => match pane_id.filter(|id| self.pane(*id).is_none()) {
                // Checked here so a bad id fails at once; the rect itself is
                // resolved when the frame is captured.
                Some(missing) => {
                    write_json_response(&response_file, json!({"error": not_found(missing)}));
                }
                None => self.queue_screenshot(pane_id, output_path, response_file),
            },
            HostRequest::HostKey { key, response_file } => {
                match super::key_str_to_egui_raw_input(&key) {
                    // Answered once a pass takes the key, or at its deadline.
                    Some(raw) => self.queue_host_key(&key, raw, &response_file),
                    None => {
                        write_json_response(
                            &response_file,
                            json!({"error": format!("{key:?} is not a key")}),
                        );
                    }
                }
            }

            HostRequest::ListContexts { response_file } => {
                let active = self.router.active().context_id;
                let contexts: Vec<Value> = self
                    .router
                    .iter()
                    .map(|ctx| {
                        json!({
                            "context_id": ctx.context_id,
                            "name": ctx.name,
                            "root": ctx.root.to_string_lossy(),
                            "description": ctx.description,
                            "parked": ctx.parked,
                            "is_active": ctx.context_id == active,
                        })
                    })
                    .collect();
                write_json_response(&response_file, json!(contexts));
            }
            HostRequest::CreateContext {
                root,
                name,
                windows,
                focus,
                response_file,
            } => {
                let reply = self.create_context_for_cli(root, name, &windows, focus);
                answer(&response_file, reply);
            }
            HostRequest::FocusContext {
                root,
                response_file,
            } => {
                let reply = match self.open_context_root(&root) {
                    Ok(context_id) => {
                        json!({"context_id": context_id, "root": self.router.active().root})
                    }
                    Err(error) => json!({"error": error}),
                };
                answer(&response_file, reply);
            }
            HostRequest::ContextRename {
                context_id,
                name,
                response_file,
            } => {
                let reply = match self.resolve_context_idx(Some(context_id), "context_rename") {
                    Ok(idx) => json!({"ok": true, "name": self.rename_context(idx, &name)}),
                    Err(error) => json!({"error": error}),
                };
                write_json_response(&response_file, reply);
            }
            HostRequest::ContextClose {
                context_id,
                response_file,
            } => {
                let result = self.close_context_for_cli(context_id);
                write_json_response(&response_file, ok_or_error(result));
            }
            HostRequest::ContextPark {
                context_id,
                parked,
                response_file,
            } => {
                let result = self
                    .resolve_context_idx(Some(context_id), "context_park")
                    .map(|idx| {
                        if parked {
                            self.park_context(idx);
                        } else {
                            self.unpark_context(idx);
                        }
                    });
                write_json_response(&response_file, ok_or_error(result));
            }
            HostRequest::SetContextRoot {
                root,
                context_id,
                response_file,
            } => {
                let reply = match self.resolve_context_idx(context_id, "set_context_root") {
                    Ok(idx) => {
                        let id = self.router.get(idx).context_id;
                        match self.commit_context_root(id, &root) {
                            Ok(()) => {
                                json!({"context_id": id, "root": self.router.get(idx).root})
                            }
                            Err(error) => json!({"error": error}),
                        }
                    }
                    Err(error) => json!({"error": error}),
                };
                answer(&response_file, reply);
            }
            HostRequest::SetContextDescription {
                description,
                context_id,
                response_file,
            } => {
                let reply = match self.resolve_context_idx(context_id, "set_context_description") {
                    Ok(idx) => {
                        let description = description.trim();
                        self.router.get_mut(idx).description =
                            (!description.is_empty()).then(|| description.to_string());
                        self.mark_workspace_dirty();
                        json!({"context_id": self.router.get(idx).context_id})
                    }
                    Err(error) => json!({"error": error}),
                };
                answer(&response_file, reply);
            }
        }
    }

    fn focus_pane(&mut self, pane_id: PaneId) -> Result<(), String> {
        if self.active_focused_pane_id() == Some(pane_id) || self.pane_navigate(pane_id) {
            Ok(())
        } else {
            Err(not_found(pane_id))
        }
    }

    fn type_into_pane(&mut self, pane_id: PaneId, text: &str, submit: bool) -> Result<(), String> {
        if submit && self.submit_in_flight(pane_id) {
            return Err(format!("pane {pane_id} is still answering another --submit"));
        }
        let pane = self.pane_mut(pane_id).ok_or_else(|| not_found(pane_id))?;
        if pane.exited {
            return Err(format!("the process in pane {pane_id} has exited"));
        }
        // Enter is a carriage return on the wire.
        let text = text.replace("\\n", "\n").replace('\n', "\r");
        pane.write(text.into_bytes());
        Ok(())
    }

    /// One pane as `plexi pane list` and `plexi pane info` report it.
    fn pane_info(&self, pane_id: PaneId) -> Option<Value> {
        let win_idx = self
            .windows
            .iter()
            .position(|win| win.panes.contains_key(&pane_id))?;
        let win = &self.windows[win_idx];
        let pane = win.panes.get(&pane_id)?;
        Some(json!({
            "id": pane_id,
            "type": "terminal",
            "title": pane.name.as_deref().unwrap_or("terminal"),
            "name": pane.name,
            "pty_title": pane.pty_title,
            "focused": win_idx == self.active_window
                && self.active_focused_pane_id() == Some(pane_id),
            "context_id": win.context_id,
            "context_name": self.context_name_for(win.context_id),
            "context_description": self.context_description_for(win.context_id),
            "context_root": self.context_root_for(win.context_id),
            "window_id": win.window_id,
            "cwd": pane.cwd(),
            "running": pane.activity == Some(Activity::Running),
            "exited": pane.exited,
            "exit_status": pane.exit_status,
        }))
    }

    fn handle_spawn(&mut self, request: HostRequest) {
        let HostRequest::SpawnPane {
            layout,
            args,
            from_pane_id,
            response_file,
            ephemeral,
            cwd,
            no_focus,
            context_name,
            name,
        } = request
        else {
            return;
        };
        let command = match args.as_slice() {
            [] => None,
            [one] => Some(one.clone()),
            many => Some(crate::host::shell::shell_join(many)),
        };
        let result = self.spawn_pane(
            layout.as_deref(),
            command,
            from_pane_id,
            ephemeral,
            cwd.map(PathBuf::from),
            !no_focus,
            context_name.as_deref(),
        );
        let reply = match result {
            Ok(pane_id) => {
                log::info!("pane_ipc: spawn_pane pane_id={pane_id} layout={layout:?}");
                if let Some(pane) = self.pane_mut(pane_id).filter(|_| name.is_some()) {
                    // Locked, so a terminal title cannot replace it.
                    pane.name_locked = true;
                    pane.name = name;
                }
                self.mark_workspace_dirty();
                json!({"pane_id": pane_id})
            }
            Err(error) => {
                log::warn!("pane_ipc: spawn_pane: {error}");
                json!({"error": error})
            }
        };
        if let Some(file) = &response_file {
            write_json_response(file, reply);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_pane(
        &mut self,
        layout: Option<&str>,
        command: Option<String>,
        from_pane_id: Option<PaneId>,
        ephemeral: bool,
        cwd: Option<PathBuf>,
        focus: bool,
        context_name: Option<&str>,
    ) -> Result<PaneId, String> {
        let layout = Layout::parse(layout)?;
        if let Some(dir) = cwd.as_ref().filter(|dir| !dir.is_dir()) {
            return Err(format!("{} is not a directory", dir.display()));
        }
        let win_idx = match (context_name, from_pane_id) {
            (Some(name), _) => {
                let context_id = self
                    .router
                    .iter()
                    .find(|ctx| ctx.name.displayed() == name)
                    .map(|ctx| ctx.context_id)
                    .ok_or_else(|| format!("no context is named {name:?}"))?;
                self.window_shown_in(context_id)
                    .ok_or_else(|| format!("context {name:?} has no window"))?
            }
            (None, Some(pane_id)) => self
                .find_pane_in_any_window(pane_id)
                .map(|(win, _)| win)
                .ok_or_else(|| not_found(pane_id))?,
            (None, None) => self.active_window,
        };
        let context_id = self.windows[win_idx].context_id;
        // The caller's pane, when it is in that window; else what has focus.
        let anchor = from_pane_id
            .filter(|id| self.windows[win_idx].panes.contains_key(id))
            .or_else(|| self.focused_tab_anchor(win_idx));
        let cwd = cwd.or_else(|| match (&layout, anchor) {
            (Layout::Split { .. }, Some(anchor)) => self.pane(anchor).and_then(Pane::cwd),
            _ => Some(self.tab_cwd(win_idx, anchor)),
        });
        let context = self.pane_context_env_for_context(context_id);
        let command = command.map(|command| LaunchCommand {
            command,
            close_on_exit: ephemeral,
        });
        let mut launch = self.terminal_launch(context, cwd, command);
        launch.ephemeral = ephemeral;
        let pane = self
            .construct_terminal(launch)
            .map_err(|error| error.to_string())?;
        let pane_id = pane.id;

        let was_active = self.active_window;
        let was_focused = self.windows[win_idx].focused_pane;
        match (layout, anchor) {
            (Layout::NewWindow, _) => {
                let grid_y = self.windows[win_idx].grid_y;
                let grid_x = self.next_page_x(context_id, grid_y);
                self.install_new_window(grid_x, grid_y, context_id, pane);
            }
            (_, None) => {
                self.install_window_root(win_idx, pane);
            }
            (Layout::Tab, Some(anchor)) => {
                self.install_tab(win_idx, Some(anchor), pane)?;
            }
            (Layout::Split { vertical, first }, Some(anchor)) => {
                let window = &self.windows[win_idx];
                let tile = window
                    .tree
                    .tiles
                    .find_pane(&anchor)
                    .ok_or_else(|| format!("pane {anchor} has no place in the layout"))?;
                // A split beside a tab goes beside the whole tab group.
                let target_tile = window.find_ancestor_tabs(tile).map_or(tile, |(tabs, _)| tabs);
                let old_window_id = window.window_id;
                self.install_split(
                    SplitPlacement {
                        win_idx,
                        target_tile,
                        vertical,
                        new_pane_first: first,
                        keep_focus: !focus,
                    },
                    pane,
                )?;
                if focus {
                    self.push_focus_history(old_window_id, was_focused);
                }
            }
        }
        if focus {
            self.pane_navigate(pane_id);
        } else {
            self.active_window = was_active;
            if was_focused.is_some() {
                self.restore_window_focused_pane(win_idx, was_focused);
                self.windows[win_idx].reconcile_stale_tiles();
            }
        }
        Ok(pane_id)
    }

    /// The window `context_id` shows: its remembered one, else its first.
    fn window_shown_in(&self, context_id: u64) -> Option<usize> {
        let remembered = self.context_active_window.get(&context_id);
        self.windows
            .iter()
            .position(|w| w.context_id == context_id && Some(&w.window_id) == remembered)
            .or_else(|| self.windows.iter().position(|w| w.context_id == context_id))
    }

    fn create_context_for_cli(
        &mut self,
        root: Option<PathBuf>,
        name: Option<String>,
        windows: &[String],
        focus: bool,
    ) -> Value {
        let was_active = self.router.active_idx();
        let wanted = name.clone().or_else(|| {
            let root = root.as_ref()?;
            Some(root.file_name()?.to_string_lossy().into_owned())
        });
        match root {
            Some(root) => self.new_context_at_path(root),
            None => self.new_context(),
        }
        let idx = self.router.active_idx();
        let context_id = self.router.active().context_id;
        if let Some(name) = name {
            self.router.get_mut(idx).name = crate::host::context::ContextName::custom(name);
        }
        let grid_y = self.windows[self.active_window].grid_y;
        for command in windows {
            let context = self.pane_context_env_for_context(context_id);
            let cwd = self.default_page_cwd();
            let launch = self.terminal_launch(
                context,
                Some(cwd),
                Some(LaunchCommand {
                    command: command.clone(),
                    close_on_exit: false,
                }),
            );
            let grid_x = self.next_page_x(context_id, grid_y);
            self.create_page_at(grid_x, grid_y, context_id, launch);
        }
        let pages: Vec<Value> = self
            .windows
            .iter()
            .filter(|win| win.context_id == context_id)
            .map(|win| json!({"window_id": win.window_id, "grid_x": win.grid_x, "grid_y": win.grid_y}))
            .collect();
        let created = self.router.get(idx).name.displayed().to_string();
        if !focus {
            self.switch_workspace(was_active);
        }
        self.mark_workspace_dirty();
        json!({
            "context_id": context_id,
            "windows": pages,
            "auto_name_collision_with": wanted.filter(|wanted| *wanted != created),
            "name": created,
        })
    }

    fn request_stop(&mut self, response_file: Option<String>) {
        // Every caller needs an answer, or it times out and kills the host.
        // The first caller's token is kept.
        if response_file.is_some()
            && (self.quit_coordinator.stop_reply_pending() || self.quit_coordinator.is_active())
        {
            return answer(
                &response_file,
                json!({
                    "ok": false,
                    "error_code": "host_stop_in_progress",
                    "error": "The host is already handling a quit request",
                }),
            );
        }
        self.quit_coordinator.queue_host_stop(response_file, false);
    }

    /// Bring the window back in front of the person, from any state.
    pub(crate) fn show_host_window(&self) {
        use egui::ViewportCommand as Command;
        for command in [
            Command::Visible(true),
            Command::Minimized(false),
            Command::Focus,
        ] {
            self.ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, command);
        }
        crate::platform::attention::activate();
        self.ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// The active context's layout, without pane content. Rectangles are in
    /// points, from the last drawn frame: null for a pane not drawn yet.
    fn workspace_snapshot(&self) -> Value {
        use super::input_owner::InputOwner;
        let input_owner = match self.input_owner(&self.ctx) {
            InputOwner::Pane(pane_id) => json!({"kind": "pane", "pane_id": pane_id}),
            InputOwner::Overlay(_) => json!({"kind": "overlay"}),
            InputOwner::OsUnfocused => json!({"kind": "os_unfocused"}),
            InputOwner::Nobody => json!({"kind": "nobody"}),
        };
        let context_id = self.router.active().context_id;
        let active = self.windows[self.active_window].window_id;
        let mut panes = Vec::new();
        for window in self.windows.iter().filter(|w| w.context_id == context_id) {
            let on_screen = window.window_id == active;
            let shown = window
                .tree
                .root()
                .map(|root| crate::spatial::tiling::visible_panes(&window.tree.tiles, root))
                .unwrap_or_default();
            let mut ids: Vec<PaneId> = window.panes.keys().copied().collect();
            ids.sort_unstable();
            for pane_id in ids {
                let tile = window.tree.tiles.find_pane(&pane_id);
                let visible = on_screen
                    && shown.contains(&pane_id)
                    && window.zoomed_pane.is_none_or(|zoomed| tile == Some(zoomed));
                let bounds = tile
                    .filter(|_| visible)
                    .and_then(|tile| window.tree.tiles.rect(tile))
                    .map(|rect| {
                        json!({"min": [rect.min.x, rect.min.y], "max": [rect.max.x, rect.max.y]})
                    });
                panes.push(json!({
                    "pane_id": pane_id,
                    "window_id": window.window_id,
                    "visible": visible,
                    "bounds": bounds,
                }));
            }
        }
        json!({
            "context_id": context_id,
            "window_id": active,
            "focused_pane": self.active_focused_pane_id(),
            "panes": panes,
            "input_owner": input_owner,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_blank_lines_are_trimmed_and_inner_ones_kept() {
        let mut lines: Vec<String> = ["a", "", "b", " ", ""].map(String::from).into();
        trim_trailing_blank(&mut lines);
        assert_eq!(lines, ["a", "", "b"]);
    }

    #[test]
    fn layout_names_are_checked() {
        assert!(matches!(
            Layout::parse(None),
            Ok(Layout::Split { vertical: true, first: false })
        ));
        assert!(Layout::parse(Some("overlay")).is_err());
    }
}
