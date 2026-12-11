//! Context create, rename, close, focus and zoom requests.

use crate::app::PlexiApp;
use crate::rpc::write_json_response;

/// Pair each created pane with the command it launched, for the `context_sub:`
/// trace. A plain shell renders as `<shell>` rather than `None`, so the log
/// reads the same way whether or not `--command` was given.
///
/// Zips defensively: if the host ever creates a different number of panes than
/// commands requested, the trace shows the panes it actually made rather than
/// panicking inside a log statement.
fn launched_pairs<'a>(pane_ids: &[u64], commands: &'a [Option<String>]) -> Vec<(u64, &'a str)> {
    pane_ids
        .iter()
        .zip(commands.iter())
        .map(|(id, cmd)| (*id, cmd.as_deref().unwrap_or("<shell>")))
        .collect()
}

impl PlexiApp {
    pub(super) fn handle_context_request(
        &mut self,
        origin: crate::broker::caller::RequestOrigin,
        cmd: &plexi_protocol::HostRequest,
    ) {
        match cmd {
            plexi_protocol::HostRequest::ContextRename {
                context_id,
                name,
                response_file,
            } => {
                let reply = match self.router.position(|c| c.context_id == *context_id) {
                    Some(idx) => {
                        serde_json::json!({"ok":true, "name":self.rename_context(idx, name)})
                    }
                    None => serde_json::json!({"error":format!("context {context_id} not found")}),
                };
                write_json_response(response_file, reply);
            }
            plexi_protocol::HostRequest::ContextClose {
                context_id,
                response_file,
            } => {
                let reply = match self.close_context_for_cli(*context_id) {
                    Ok(()) => serde_json::json!({"ok":true}),
                    Err(error) => serde_json::json!({"error":error}),
                };
                write_json_response(response_file, reply);
            }
            plexi_protocol::HostRequest::ContextPark {
                context_id,
                parked,
                response_file,
            } => {
                let reply = match self.router.position(|c| c.context_id == *context_id) {
                    Some(idx) => {
                        if *parked {
                            self.park_context(idx);
                        } else {
                            self.unpark_context(idx);
                        }
                        serde_json::json!({"ok":true})
                    }
                    None => serde_json::json!({"error":format!("context {context_id} not found")}),
                };
                write_json_response(response_file, reply);
            }
            plexi_protocol::HostRequest::CreateContext {
                root,
                name,
                parent_name,
                parent_context_id,
                windows,
                focus,
                portal_direction,
                anchor_pane,
                response_file,
            } => {
                // The panes this request creates are admitted from its
                // verified source; an uncaptured peer creates nothing.
                let caller = match self.resolve_launch_source(&origin, None) {
                    Ok(caller) => caller,
                    Err(error) => {
                        log::warn!("pane_ipc: create_context refused: {error}");
                        if let Some(rf) = response_file {
                            write_json_response(rf, serde_json::json!({ "error": error }));
                        }
                        return;
                    }
                };
                // Map direction string to insert_split_tile params.
                // vertical=true  → side-by-side (left/right)
                // vertical=false → stacked (up/down)
                // new_pane_first=true → portal appears before the existing pane (left/up)
                let (portal_vertical, portal_first) =
                    match portal_direction.as_deref().unwrap_or("right") {
                        "down" => (false, false),
                        "up" => (false, true),
                        "left" => (true, true),
                        _ => (true, false), // "right" is default
                    };
                log::info!(
                    "pane_ipc: kind=create_context root={:?} name={:?} parent_name={:?} \
                     parent_context_id={parent_context_id:?} windows={} focus={focus} \
                     direction={:?} anchor_pane={:?}",
                    root,
                    name,
                    parent_name,
                    windows.len(),
                    portal_direction,
                    anchor_pane
                );
                let mut ctx_ok = true;
                let requested_auto_name = name
                    .is_none()
                    .then(|| {
                        root.as_ref().and_then(|path| {
                            path.file_name()
                                .map(|component| component.to_string_lossy().into_owned())
                        })
                    })
                    .flatten();
                // Track which context was active before and which context was just created.
                // Windows must be placed in the new context regardless of focus state.
                let orig_ctx_id = self.router.active().context_id;
                let mut new_ctx_id = orig_ctx_id;
                if let Some(pname) = parent_name {
                    let path = root.as_ref().cloned().unwrap_or_else(|| {
                        let p = self.router.active().root.clone();
                        if p.is_absolute() {
                            p
                        } else {
                            dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/"))
                        }
                    });
                    let current_ctx_id = self.router.active().context_id;
                    let current_win_id = self.windows[self.active_window].window_id;
                    let current_focused = self.windows[self.active_window].focused_pane;
                    let spec = crate::pane_ops::ChildContextSpec::single_terminal(
                        *parent_context_id,
                        pname.clone(),
                        path,
                        portal_vertical,
                        portal_first,
                        *anchor_pane,
                        caller.source.clone(),
                    );
                    if let Err(e) = self.new_child_context(spec) {
                        log::warn!("pane_ipc: create_context with parent failed: {e}");
                        ctx_ok = false;
                    } else {
                        let idx = self.router.len() - 1;
                        if let Some(n) = name {
                            self.router.get_mut(idx).name =
                                crate::host::context::ContextName::custom(n);
                        } else if let Some(path) = root {
                            let context_id = self.router.get(idx).context_id;
                            let auto_name = self.auto_context_name_for_path(context_id, path);
                            self.router.get_mut(idx).name =
                                crate::host::context::ContextName::auto(auto_name);
                        }
                        let new_ctx_idx = self.router.len() - 1;
                        new_ctx_id = self.router.get(new_ctx_idx).context_id;
                        if *focus {
                            self.router
                                .push_depth(current_ctx_id, current_win_id, current_focused);
                            self.switch_workspace(new_ctx_idx);
                            log::info!(
                                "pane_ipc: zoomed into new child context ctx_id={new_ctx_id}"
                            );
                        } else {
                            log::info!(
                                "pane_ipc: created child context ctx_id={new_ctx_id} (no-focus)"
                            );
                        }
                    }
                } else {
                    if let Some(r) = root {
                        self.new_context_at_path(r.clone(), caller.source.clone());
                    } else {
                        self.new_context(caller.source.clone());
                    }
                    if let Some(n) = name {
                        let idx = self.router.len() - 1;
                        self.router.get_mut(idx).name =
                            crate::host::context::ContextName::custom(n);
                    }
                    new_ctx_id = self.router.get(self.router.len() - 1).context_id;
                }
                if ctx_ok && !windows.is_empty() {
                    let active_y = self
                        .windows
                        .iter()
                        .find(|w| w.context_id == new_ctx_id)
                        .map(|w| w.grid_y)
                        .unwrap_or_else(|| self.windows[self.active_window].grid_y);
                    let first_x = self
                        .windows
                        .iter()
                        .filter(|w| w.context_id == new_ctx_id && w.grid_y == active_y)
                        .map(|w| w.grid_x)
                        .max()
                        .map(|x| x + 1)
                        .unwrap_or(1);
                    for (new_x, cmd) in (first_x..).zip(windows) {
                        log::info!(
                            "pane_ipc: create_context window ctx_id={new_ctx_id} grid_x={new_x}"
                        );
                        let context = self.pane_context_env_for_context(new_ctx_id);
                        let cwd = self.default_page_cwd();
                        let launch = self.terminal_launch(
                            caller.source.clone(),
                            context,
                            Some(cwd),
                            Some(crate::pane_ops::construct::LaunchCommand {
                                command: cmd.clone(),
                                close_on_exit: false,
                            }),
                        );
                        self.create_page_at(new_x, active_y, new_ctx_id, launch);
                    }
                }
                // Write JSON response for callers that passed a response_file path.
                if ctx_ok {
                    if let Some(rf) = response_file {
                        let windows_info: Vec<serde_json::Value> = self
                            .windows
                            .iter()
                            .filter(|w| w.context_id == new_ctx_id)
                            .map(|w| {
                                serde_json::json!({
                                    "window_id": w.window_id,
                                    "grid_x": w.grid_x,
                                    "grid_y": w.grid_y,
                                })
                            })
                            .collect();
                        let created_context = self
                            .router
                            .iter()
                            .find(|context| context.context_id == new_ctx_id);
                        let created_name = created_context
                            .map(|context| context.name.displayed())
                            .unwrap_or_default();
                        let auto_name_collision_with = created_context
                            .filter(|context| {
                                matches!(context.name, crate::host::context::ContextName::Auto(_))
                            })
                            .and(requested_auto_name.as_deref())
                            .filter(|base| created_name != *base);
                        let response = serde_json::json!({
                            "context_id": new_ctx_id,
                            "windows": windows_info,
                            "name": created_name,
                            "auto_name_collision_with": auto_name_collision_with,
                        });
                        write_json_response(rf, response);
                    }
                }
                self.mark_workspace_dirty();
            }
            plexi_protocol::HostRequest::CreateSubContext {
                name,
                root,
                parent_context_id,
                parent_name,
                panes,
                layout,
                focus,
                anchor_pane,
                response_file,
            } => {
                let caller = match self.resolve_launch_source(&origin, None) {
                    Ok(caller) => caller,
                    Err(error) => {
                        log::warn!("pane_ipc: create_sub_context refused: {error}");
                        if let Some(rf) = response_file {
                            write_json_response(rf, serde_json::json!({ "error": error }));
                        }
                        return;
                    }
                };
                // Resolve the parent up front: everything below (depth push,
                // window bookkeeping) is relative to it, and a bad parent must
                // fail before any pane is spawned.
                let parent_idx = self.resolve_parent_context(
                    *parent_context_id,
                    parent_name.as_deref().unwrap_or_default(),
                );
                let Some(parent_idx) = parent_idx else {
                    log::warn!(
                        "pane_ipc: create_sub_context — no parent context for id={parent_context_id:?} name={parent_name:?}"
                    );
                    if let Some(rf) = response_file {
                        write_json_response(
                            rf,
                            serde_json::json!({
                                "error": format!(
                                    "no parent context for id={parent_context_id:?} name={parent_name:?}"
                                ),
                            }),
                        );
                    }
                    return;
                };
                let parent_ctx_id = self.router.get(parent_idx).context_id;
                let resolved_layout =
                    layout.unwrap_or_else(|| crate::pane_ops::default_squad_layout(panes.len()));
                log::info!(
                    "pane_ipc: kind=create_sub_context name={name:?} parent_ctx_id={parent_ctx_id} \
                     panes={} requested_layout={layout:?} layout={resolved_layout:?} focus={focus} \
                     root={} anchor_pane={anchor_pane:?}",
                    panes.len(),
                    root.display()
                );
                let spec = crate::pane_ops::ChildContextSpec {
                    parent_id: Some(parent_ctx_id),
                    parent_name: parent_name.clone().unwrap_or_default(),
                    // Named up front, not renamed after: the squad's panes are
                    // spawned with this in PLEXI_CONTEXT_NAME.
                    name: Some(name.clone()),
                    path: root.clone(),
                    // A squad reads best beside the caller, matching the
                    // `context new --parent` default.
                    portal_vertical: true,
                    portal_first: false,
                    anchor_pane: *anchor_pane,
                    panes: panes.clone(),
                    layout: resolved_layout,
                    source: caller.source,
                };
                let child = match self.new_child_context(spec) {
                    Ok(child) => child,
                    Err(e) => {
                        log::warn!("pane_ipc: create_sub_context failed: {e}");
                        if let Some(rf) = response_file {
                            write_json_response(rf, serde_json::json!({ "error": e }));
                        }
                        return;
                    }
                };
                let child_idx = self.router.len() - 1;
                // The stint-stipulated trace: parent id, child id, pane count,
                // and the command each pane launched. Pairs pane_id → cmd so a
                // "wrong agent got the wrong job" report is answerable from the
                // log alone, without re-running anything.
                let launched = launched_pairs(&child.pane_ids, panes);
                log::info!(
                    "context_sub: parent_ctx_id={parent_ctx_id} child_ctx_id={} name={name:?} \
                     pane_count={} layout={resolved_layout:?} root={} launched={launched:?}",
                    child.context_id,
                    child.pane_ids.len(),
                    root.display()
                );
                if *focus {
                    // Zoom-out must land back on the *caller's* window, which is
                    // not necessarily the globally active one — a background
                    // pane can create a squad while the user is elsewhere.
                    match child.parent_window_id {
                        Some(win_id) => {
                            self.router.push_depth(
                                parent_ctx_id,
                                win_id,
                                child.parent_focused_pane,
                            );
                            self.switch_workspace(child_idx);
                            log::info!(
                                "pane_ipc: zoomed into new sub-context ctx_id={} (return win_id={win_id})",
                                child.context_id
                            );
                        }
                        None => {
                            log::warn!(
                                "pane_ipc: create_sub_context --focus ignored — parent ctx_id={parent_ctx_id} has no window to return to"
                            );
                        }
                    }
                }
                if let Some(rf) = response_file {
                    let windows_info: Vec<serde_json::Value> = self
                        .windows
                        .iter()
                        .filter(|w| w.context_id == child.context_id)
                        .map(|w| {
                            serde_json::json!({
                                "window_id": w.window_id,
                                "grid_x": w.grid_x,
                                "grid_y": w.grid_y,
                            })
                        })
                        .collect();
                    write_json_response(
                        rf,
                        serde_json::json!({
                            "context_id": child.context_id,
                            "windows": windows_info,
                            "panes": child.pane_ids,
                        }),
                    );
                }
                self.mark_workspace_dirty();
            }
            plexi_protocol::HostRequest::FocusContext {
                root,
                response_file,
            } => {
                let reply = match self
                    .resolve_launch_source(&origin, None)
                    .and_then(|caller| self.open_context_root(root, caller.source))
                {
                    Ok(context_id) => {
                        serde_json::json!({"context_id":context_id, "root":self.router.active().root})
                    }
                    Err(error) => {
                        log::info!("context_open: rejected: {error}");
                        serde_json::json!({"error":error})
                    }
                };
                if let Some(file) = response_file {
                    write_json_response(file, reply);
                }
            }
            plexi_protocol::HostRequest::SetContextRoot {
                root,
                context_id,
                response_file,
            } => {
                let result = self
                    .set_root_context_for(&origin, *context_id)
                    .and_then(|target| self.resolve_context_idx(target, "set_context_root"))
                    .and_then(|idx| {
                        let id = self.router.get(idx).context_id;
                        let subject = crate::app::agent_tools::UseSubject::from_origin(&origin)?;
                        self.set_root_for(subject, root, id)?;
                        log::info!(
                            "set_context_root: context_id={id} caller={} applied",
                            origin.class()
                        );
                        Ok(serde_json::json!({"context_id":id, "root":self.router.get(idx).root}))
                    });
                let reply = result.unwrap_or_else(|error| {
                    log::info!("set_context_root: rejected: {error}");
                    serde_json::json!({"error":error})
                });
                if let Some(file) = response_file {
                    write_json_response(file, reply);
                }
            }
            plexi_protocol::HostRequest::SetContextDescription {
                description,
                context_id,
                response_file,
            } => {
                let reply = match self.resolve_context_idx(*context_id, "set_context_description") {
                    Ok(idx) => {
                        let trimmed = description.trim().to_string();
                        self.router.get_mut(idx).description = if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed)
                        };
                        self.mark_workspace_dirty();
                        let id = self.router.get(idx).context_id;
                        log::info!("set_context_description: context_id={id}");
                        serde_json::json!({"context_id":id})
                    }
                    Err(error) => serde_json::json!({"error":error}),
                };
                if let Some(file) = response_file {
                    write_json_response(file, reply);
                }
            }
            plexi_protocol::HostRequest::ZoomIntoContext {
                context_id,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=zoom_into_context context_id={context_id} response_file={response_file:?}"
                );
                if let Some(ctx_idx) = self.router.position(|c| c.context_id == *context_id) {
                    let current_ctx_id = self.router.active().context_id;
                    let current_win_id = self.windows[self.active_window].window_id;
                    let current_focused = self.windows[self.active_window].focused_pane;
                    self.router
                        .push_depth(current_ctx_id, current_win_id, current_focused);
                    self.switch_workspace(ctx_idx);
                    if let Some(rf) = response_file {
                        write_json_response(rf, serde_json::json!({ "context_id": context_id }));
                    }
                } else {
                    log::warn!("pane_ipc: zoom_into_context: no context with id {context_id}");
                    if let Some(rf) = response_file {
                        write_json_response(
                            rf,
                            serde_json::json!({
                                "error": format!(
                                    "no context with id {context_id} — run `plexi context list` to see live ids"
                                )
                            }),
                        );
                    }
                }
            }
            plexi_protocol::HostRequest::ZoomOutOfContext => {
                log::info!(
                    "pane_ipc: kind=zoom_out_of_context depth={}",
                    self.router.current_depth()
                );
                self.zoom_out_of_context();
            }
            plexi_protocol::HostRequest::PushPaneToSubcontext { name, pane_id } => {
                log::info!(
                    "pane_ipc: kind=push_pane_to_subcontext name={name:?} pane_id={pane_id:?}"
                );
                self.push_pane_to_subcontext(name.clone(), *pane_id);
            }
            plexi_protocol::HostRequest::MovePaneIntoContext {
                pane_id,
                context_id,
                response_file,
            } => {
                log::info!(
                    "pane_ipc: kind=move_pane_into_context pane_id={pane_id} context_id={context_id}"
                );
                let reply = match self.move_pane_into_child_context(*pane_id, *context_id) {
                    Ok(context) => serde_json::json!({
                        "ok": true,
                        "pane_id": pane_id,
                        "context_id": context_id,
                        "context": context,
                    }),
                    Err(error) => serde_json::json!({ "error": error }),
                };
                if let Some(file) = response_file {
                    write_json_response(file, reply);
                }
            }
            _ => log::error!("pane_ipc: handle_context_request: misrouted request, dropping"),
        }
    }
}

#[cfg(test)]
mod context_sub_trace_tests {
    use super::launched_pairs;

    /// The stint-stipulated trace must name the command each pane launched, so
    /// "agent 2 got the wrong job" is answerable from `plexi.log` alone.
    #[test]
    fn pairs_each_pane_with_its_command() {
        let cmds = vec![
            Some("cm review".to_string()),
            Some("cm test".to_string()),
            Some("cm".to_string()),
        ];
        assert_eq!(
            launched_pairs(&[317, 318, 319], &cmds),
            vec![(317, "cm review"), (318, "cm test"), (319, "cm")]
        );
    }

    /// A plain shell reads as `<shell>`, not `None` — the log line has the same
    /// shape whether or not `--command` was given.
    #[test]
    fn a_plain_shell_is_named_not_null() {
        assert_eq!(
            launched_pairs(&[42, 43], &[None, None]),
            vec![(42, "<shell>"), (43, "<shell>")]
        );
    }

    /// Never panic inside a log statement: a length mismatch reports the panes
    /// actually created rather than taking the host down.
    #[test]
    fn length_mismatch_reports_what_exists() {
        assert_eq!(
            launched_pairs(&[1], &[Some("a".into()), Some("b".into())]),
            vec![(1, "a")]
        );
        assert_eq!(launched_pairs(&[1, 2], &[Some("a".into())]), vec![(1, "a")]);
    }
}
