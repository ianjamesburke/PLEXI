//! Lifecycle methods — per-frame drain and tick operations on PlexiApp.

use crate::host::pane::ObservedAgentProcess;
use crate::host::pane_lifecycle::{ExitStatus, PaneLifecycleEvent, Provenance, Source};
use egui_term::PtyEvent;

use super::PendingNotification;
use super::PlexiApp;

const MAX_SLOT_CONTENT_SIZE: usize = 10 * 1024 * 1024;

use crate::rpc::{write_json_response, write_response};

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

fn pane_slots_json(pane: &crate::host::pane::Pane) -> serde_json::Value {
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
    pub(super) fn drain_pane_cmd_channel(&mut self) {
        while let Ok(message) = self.pane_ipc_rx.try_recv() {
            self.service_pane_ipc_message(message);
        }
        self.drain_launch_preparations();
        self.drain_pending_user_commands();
        self.drain_user_command_runs();
        self.drain_event_subscribe_channel();
    }

    /// Service CLI/MCP subscribe *and* publish requests routed from socket
    /// connection threads. The UI thread owns the grant store, so identity
    /// resolution + the broker check happen here; the connection thread streams
    /// deliveries (subscribe) or awaits one reply (publish) afterward. Grants
    /// are reloaded from disk first so a just-granted permission applies without
    /// a host restart.
    /// Resolve one subscribe request's caller on the host thread and admit
    /// it. A raw CLI-socket request (no `context_id_override`) is resolved
    /// from its classified peer: a pane subscribes under the authority and
    /// scope revision captured at socket admission.
    pub(crate) fn admit_subscribe_request(
        &mut self,
        mut req: crate::host::event_subscriptions::HostSubscribeRequest,
    ) {
        use crate::host::event_subscriptions::{HostSubscribeReply, SubscriberAuthority};

        if req.context_id_override.is_none() {
            let (verified_pane_id, context_id, workspace_root) =
                self.resolve_event_bus_caller(req.socket_caller.as_ref());
            req.from_pane_id = verified_pane_id;
            req.context_id_override = context_id;
            req.workspace_root_override = workspace_root;
            req.subscriber_authority = Self::subscriber_authority(req.socket_caller.as_ref());
            if let SubscriberAuthority::Pane(admitted) = &req.subscriber_authority {
                match admitted.current() {
                    Ok(live) => req.workspace_root_override = Some(live.scope().workspace_root),
                    Err(error) => {
                        let message = error.request_error();
                        log::info!("event_subscriptions: refused socket subscription: {message}");
                        let _ = req.reply.send(HostSubscribeReply::Err { message });
                        return;
                    }
                }
            }
        }
        // When a parent master pane subscribes to its spawned child worker's
        // `plexi.pane::lifecycle` stream across a sub-context boundary, bind the
        // subscription to that child's context and grant a session allow for
        // that child so Tier 1 escalation (`Worker -> Master`) does not prompt.
        if req.publisher_plugin_id == crate::host::pane_lifecycle::PUBLISHER {
            if let (Some(caller_id), Some(target_pane_id)) = (
                req.from_pane_id,
                req.resource_id
                    .as_deref()
                    .and_then(|s| s.parse::<u64>().ok()),
            ) {
                let target_parent = self
                    .windows
                    .iter()
                    .find_map(|window| window.panes.get(&target_pane_id))
                    .and_then(|pane| pane.as_terminal())
                    .and_then(|term| term.parent_owner.as_ref());
                let requester = match &req.subscriber_authority {
                    SubscriberAuthority::Pane(scope) => match scope.current() {
                        Ok(live) => Some(live.principal()),
                        Err(error) => {
                            let message = error.request_error();
                            log::info!(
                                "event_subscriptions: refused parent subscription: {message}"
                            );
                            let _ = req.reply.send(HostSubscribeReply::Err { message });
                            return;
                        }
                    },
                    _ => None,
                };
                if let Some(parent) = requester
                    .as_ref()
                    .filter(|p| p.number() == caller_id && Some(*p) == target_parent)
                {
                    let target_ctx_id = self
                        .windows
                        .iter()
                        .find_map(|win| {
                            win.panes
                                .contains_key(&target_pane_id)
                                .then_some(win.context_id)
                        })
                        .or_else(|| {
                            self.host
                                .pane_lifecycle(target_pane_id)
                                .map(|s| s.context_id)
                        });
                    if let Some(t_ctx_id) = target_ctx_id {
                        req.context_id_override = Some(t_ctx_id);
                    }
                    if let Some(ref ws) = req.workspace_root_override {
                        self.host_subscriptions.allow_parent_child_lifecycle(
                            parent,
                            target_pane_id,
                            ws,
                        );
                    }
                }
            }
        }
        // `Allow`/`Deny`/undeclared answer the transport inline; `Ask`
        // returns a parked consent we surface as a host modal next frame.
        if let Some(consent) = self.host_subscriptions.classify_subscribe_request(req) {
            self.pending_event_consents.push_back(consent);
        }
    }

    fn drain_event_subscribe_channel(&mut self) {
        self.pending_event_consents
            .retain(|consent| !consent.is_cancelled());
        self.observe_pane_spawns();
        // Pull all pending requests before reloading posture so the reload
        // happens at most once per frame regardless of request count.
        let mut subscribe_reqs = Vec::new();
        while let Ok(req) = self.event_subscribe_rx.try_recv() {
            subscribe_reqs.push(req);
        }
        let mut publish_reqs = Vec::new();
        while let Ok(req) = self.event_publish_rx.try_recv() {
            publish_reqs.push(req);
        }
        if subscribe_reqs.is_empty() && publish_reqs.is_empty() {
            return;
        }
        self.host_subscriptions.reload(&crate::config::config_dir());
        // Resolve the caller's host-established origin here, at the point of
        // dispatch — never cached, never trusted verbatim from the wire
        // (stint 0724 Phase D). A request whose sender already resolved its
        // own origin (host MCP, a WASM/Python plugin's own subscribe path) is
        // left untouched; only the raw CLI-socket shape (`context_id_override
        // == None`) is resolved here, preferring kernel-verified
        // `peer_ancestry` over the client-forwarded `from_pane_id` claim.
        for req in subscribe_reqs {
            self.admit_subscribe_request(req);
        }
        for mut req in publish_reqs {
            if req.context_id_override.is_none() {
                let (verified_pane_id, context_id, workspace_root) =
                    self.resolve_event_bus_caller(req.socket_caller.as_ref());
                req.from_pane_id = verified_pane_id;
                req.context_id_override = context_id;
                req.workspace_root_override = workspace_root;
            }
            if let Some(consent) = self.host_subscriptions.classify_publish_request(req) {
                self.pending_event_consents.push_back(consent);
            }
        }
    }

    /// Point focus at the window and tile that own `from_pane_id` so a
    /// spawn lands beside its caller, returning `(target_window,
    /// focused_pane_before_redirect)`. The caller restores that saved pane
    /// through `restore_window_focused_pane` once the launch settles.
    /// `kind` only names the caller in the log line. No `from_pane_id`, or
    /// one that names no live pane, leaves focus alone and reports
    /// `fallback_win`.
    fn redirect_focus_to_spawn_origin(
        &mut self,
        from_pane_id: Option<plexi_host_model::model::PaneId>,
        kind: &str,
        fallback_win: usize,
    ) -> (usize, Option<egui_tiles::TileId>) {
        let Some(from_id) = from_pane_id else {
            return (fallback_win, self.windows[fallback_win].focused_pane);
        };
        match self.find_pane_in_any_window(from_id) {
            Some((fw, ft)) => {
                log::info!(
                    "pane_ipc: spawn_pane {kind}: targeting from_pane_id={from_id} win_idx={fw}"
                );
                let saved = self.windows[fw].focused_pane;
                self.active_window = fw;
                self.set_window_focused_pane(fw, ft);
                (fw, saved)
            }
            None => {
                log::warn!(
                    "pane_ipc: spawn_pane {kind}: from_pane_id={from_id} not found, using focused pane"
                );
                (fallback_win, self.windows[fallback_win].focused_pane)
            }
        }
    }

    /// The agents-API caller for `origin`, from the host's classification
    /// only (stint 1285). A pane is scoped to its live context root; the
    /// requested workspace or working directory outside it is denied.
    /// A placement anchor is authorized apart from who the caller is
    /// (stint 1285): a pane may place beside a pane of its own context, an
    /// outside process and host code beside any pane they name, a plugin
    /// beside none. It never changes whose grants the worker runs under.
    fn authorize_agent_anchor(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        anchor: Option<u64>,
    ) -> Result<(), String> {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        let Some(anchor) = anchor else {
            return Ok(());
        };
        let (anchor_window, _) = self
            .find_pane_in_any_window(anchor)
            .ok_or_else(|| format!("anchor pane {anchor} not found"))?;
        match origin {
            RequestOrigin::Socket(SocketCaller::Pane(pane)) => {
                if self.windows[anchor_window].context_id == pane.context_id {
                    Ok(())
                } else {
                    Err(format!("anchor pane {anchor} is outside the caller's context"))
                }
            }
            RequestOrigin::Socket(SocketCaller::External(_))
            | RequestOrigin::HostUi
            | RequestOrigin::HostSystem => Ok(()),
            RequestOrigin::Socket(SocketCaller::Unidentified(_))
            | RequestOrigin::InjectedInput(_)
            | RequestOrigin::SpawnQueue
            | RequestOrigin::PluginGuest(_) => {
                Err(format!("this caller cannot place a worker beside pane {anchor}"))
            }
        }
    }

    pub(crate) fn agents_caller(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        payload: &serde_json::Value,
    ) -> Result<crate::agent::runs::AgentsCaller, String> {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        let socket = match origin {
            RequestOrigin::Socket(caller) => caller,
            other => return Err(format!("the agents API is not served to {}", other.class())),
        };
        let principal = socket
            .principal()
            .ok_or_else(|| "the caller could not be identified".to_string())?;
        let SocketCaller::Pane(pane) = socket else {
            return Ok(crate::agent::runs::AgentsCaller::Principal {
                principal,
                acting_for: None,
                agent: None,
                context_root: None,
                context_denied: false,
            });
        };
        let pane_id = pane.terminal_pane;
        if self.pane_principal(pane_id).as_ref() != Some(&pane.authority.principal()) {
            return Err("the pane requester has expired".into());
        }
        let context_root = self.pane_context_authority_root(pane_id);
        let path_of = |key: &str| {
            payload
                .get(key)
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
        };
        let context_denied = path_of("execution_cwd")
            .or_else(|| path_of("workspace"))
            .is_some_and(|p| {
                context_root.as_ref() != Some(&crate::platform::path::canonical_or_self(&p))
                    || !self.pane_may_access_context_root(pane_id, &p)
            })
            || path_of("caller_cwd").is_some_and(|p| !self.pane_may_access_context_root(pane_id, &p));
        let agent = self.team_member_for_pane(pane_id);
        log::info!(
            "agents_api: caller pane={pane_id} agent={agent:?} context_root={context_root:?} context_denied={context_denied}"
        );
        Ok(crate::agent::runs::AgentsCaller::Principal {
            principal,
            acting_for: None,
            agent,
            context_root,
            context_denied,
        })
    }

    /// Why `origin` may not report for `target` (stint 1285): a socket
    /// caller reports only for its own pane, by its terminal or the view
    /// covering it. Host code reports for any pane.
    fn foreign_report(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        target: plexi_host_model::model::PaneId,
    ) -> Option<String> {
        use crate::broker::caller::SocketCaller;
        match origin.socket_caller()? {
            SocketCaller::Pane(pane)
                if (pane.visible_pane == target || pane.terminal_pane == target)
                    && self.pane_principal(pane.terminal_pane).as_ref()
                        == Some(&pane.authority.principal()) =>
            {
                None
            }
            SocketCaller::Pane(pane) => Some(format!(
                "pane {} cannot act as pane {target}",
                pane.terminal_pane
            )),
            caller => Some(format!(
                "a {} caller cannot act as pane {target}",
                caller.class()
            )),
        }
    }

    /// [`super::attention_queue::file_pane_needs_you`] as the live pane `pane_id`.
    fn file_pane_needs_you(
        &self,
        pane_id: plexi_host_model::model::PaneId,
        kind: crate::broker::gate::NeedsYouKind,
        summary: String,
        session_id: Option<String>,
        explicit_ask: bool,
    ) -> Result<String, String> {
        let owner = self
            .pane_principal(pane_id)
            .ok_or("pane has no live authority")?;
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .map_err(|error| {
                    log::info!("needs_you: could not file for pane {pane_id}: {error}");
                    error.to_string()
                })?;
        super::attention_queue::file_pane_needs_you(
            &monitor,
            owner,
            pane_id,
            kind,
            summary,
            session_id,
            explicit_ask,
        )
    }

    fn withdraw_exited_agent_attention(&mut self, pane_id: u64) {
        self.forget_prompts(pane_id);
        self.withdraw_agent_attention_items(
            pane_id,
            crate::broker::gate::AgentQuestionEnd::AgentExited,
        );
    }

    /// Admit `caller` to read the agents dashboard of `workspace`: a pane
    /// within its own context scope, an outside process once approved for
    /// this workspace. The permit is what list, open and follow commit
    /// against; anything else is refused (stints 1285, 1716).
    pub(crate) fn admit_dashboard_workspace(
        &self,
        caller: &crate::broker::caller::SocketCaller,
        workspace: &str,
    ) -> Result<
        crate::broker::permit::Permit<crate::broker::permit::ReadDashboard>,
        super::socket_policy::Refusal,
    > {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        let refuse = |message: String| {
            log::info!("command_view: refused workspace={workspace} caller={}: {message}", caller.class());
            super::socket_policy::Refusal { code: "permission_denied", message }
        };
        let dashboard = crate::release::ReleaseFeature::AgentsDashboard;
        if !crate::release::feature_enabled(dashboard) {
            let refusal = refuse(crate::release::feature_unavailable_text(dashboard));
            return Err(super::socket_policy::Refusal {
                code: "experiment_disabled",
                ..refusal
            });
        }
        // Resolved once: containment, approval and every read use this path.
        let canonical =
            crate::broker::permit::ReadDashboard::canonical(std::path::Path::new(workspace));
        let path = canonical.as_path();
        if let SocketCaller::Pane(pane) = caller {
            if !self.pane_may_access_context_root(pane.terminal_pane, path) {
                return Err(refuse(format!(
                    "{workspace} is outside pane {}'s context",
                    pane.terminal_pane
                )));
            }
        }
        super::agent_tools::UseSubject::from_origin(&RequestOrigin::Socket(caller.clone()))
            .and_then(|subject| subject.admit_dashboard_read(path))
            .map_err(refuse)
    }

    /// The permit a dashboard `list` or `open` of `workspace` commits against.
    /// Desktop and host code read as themselves and hold none (`Ok(None)`);
    /// a socket caller is bound to the workspace it named, and any other
    /// origin is not served.
    fn dashboard_read_permit(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        workspace: &std::path::Path,
    ) -> Result<
        Option<crate::broker::permit::Permit<crate::broker::permit::ReadDashboard>>,
        super::socket_policy::Refusal,
    > {
        use crate::broker::caller::RequestOrigin;
        match origin {
            RequestOrigin::HostUi | RequestOrigin::HostSystem => Ok(None),
            RequestOrigin::Socket(caller) => self
                .admit_dashboard_workspace(caller, &workspace.to_string_lossy())
                .map(Some),
            RequestOrigin::InjectedInput(_)
            | RequestOrigin::PluginGuest(_)
            | RequestOrigin::SpawnQueue => {
                Err(super::socket_policy::Refusal {
                    code: "permission_denied",
                    message: format!("the agents dashboard is not served to {}", origin.class()),
                })
            }
        }
    }

    /// The context a `set_context_root` request may name: a pane caller's
    /// own context (a different `context_id` is refused), an explicit one
    /// for an outside process, and the named or active one for host code.
    fn set_root_context_for(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        requested: Option<u64>,
    ) -> Result<Option<u64>, String> {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        match origin {
            RequestOrigin::Socket(SocketCaller::Pane(pane)) => match requested {
                Some(id) if id != pane.context_id => Err(format!(
                    "permission_denied: pane {} may set only its own context's root, not context {id}",
                    pane.terminal_pane
                )),
                _ => Ok(Some(pane.context_id)),
            },
            RequestOrigin::Socket(SocketCaller::External(_)) => requested.map(Some).ok_or_else(|| {
                "permission_denied: a process outside Plexi names no context; set the root from a pane in that context or from the Plexi window".to_string()
            }),
            RequestOrigin::Socket(SocketCaller::Unidentified(reason)) => Err(format!(
                "permission_denied: caller identity could not be established: {reason}"
            )),
            RequestOrigin::InjectedInput(_)
            | RequestOrigin::PluginGuest(_)
            | RequestOrigin::SpawnQueue => Err(format!(
                "permission_denied: set_context_root is not served to {}",
                origin.class()
            )),
            RequestOrigin::HostUi | RequestOrigin::HostSystem => Ok(requested),
        }
    }

    fn refuse_cross_pane(&self, kind: &str, error: &str, claimed: u64, response_file: &str) {
        log::info!("pane_ipc: kind={kind} refused: {error}");
        write_json_response(
            response_file,
            serde_json::json!({
                "ok": false,
                "pane_id": claimed,
                "error_code": "permission_denied",
                "error": error,
            }),
        );
    }

    /// Run one `AgentSpawn` request and return its JSON reply. Shared by the IPC
    /// arm and `agent open` (stint 1396), so a started named agent is launched
    /// exactly as `plexi agent start` launches it.
    pub(crate) fn agent_spawn_reply(
        &mut self,
        origin: &crate::broker::caller::RequestOrigin,
        request: &plexi_protocol::HostRequest,
    ) -> serde_json::Value {
        match super::agent_open::admit_agent_mesh_route("AgentSpawn") {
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
        _admitted: super::agent_open::AdmittedAgentMeshRoute,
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
        let super::launch_plan::LaunchCaller {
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
        // pane lands. With `agent_children` on it joins the pane's child
        // context, the one `agent call` uses; `--subcontext`, `agent start`
        // and parentless spawns are never children.
        let child_parent = effective_parent.filter(|_| subcontext.is_none() && !*focus);
        let children = child_parent.is_some()
            && crate::release::feature_enabled(crate::release::ReleaseFeature::AgentChildren);
        let children_context = child_parent
            .filter(|_| children)
            .map(Self::agent_children_context_name);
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
                subcontext: subcontext.as_deref().or(children_context.as_deref()),
                from_pane_id: effective_parent,
                cwd_override: cwd.as_deref().map(std::path::PathBuf::from),
                run_token: None,
                conjoined: children,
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
        caller: super::launch_plan::LaunchCaller,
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
                false,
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
                let profile_dir = crate::config::config_dir();
                let persisted = crate::cli::agent::persist_agent_done_result(
                    *pane_id,
                    &agent_label,
                    agent_harness.as_deref(),
                    session_id.as_deref(),
                    summary_str,
                    &committed,
                    &workspace_roots,
                    &profile_dir,
                );
                let (result_md_path, result_json_path) = match persisted {
                    Ok((md_p, js_p, _, _)) => (
                        Some(md_p.to_string_lossy().into_owned()),
                        Some(js_p.to_string_lossy().into_owned()),
                    ),
                    Err(e) => {
                        log::warn!("agent_done: failed to persist result for pane {pane_id}: {e}");
                        (None, None)
                    }
                };
                self.withdraw_agent_attention_items(
                    *pane_id,
                    crate::broker::gate::AgentQuestionEnd::AgentDone,
                );
                if !self.pane_has_parent_agent(*pane_id) {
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
                self.report_agent_attention(
                    *pane_id,
                    &plexi_protocol::AgentState::Completed,
                    (!summary_str.is_empty()).then_some(summary_str),
                );
                if self.fleet_focused_pane() == Some(*pane_id) {
                    self.mark_agent_seen(*pane_id);
                }
                self.mark_workspace_dirty();
                let provenance = Provenance {
                    source: Source::LegacyReport,
                    agent_label: agent_label.clone(),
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
                self.record_child_agent_result(
                    parent_pane_id,
                    crate::workspace::QueuedChildResult {
                        child_pane_id: *pane_id,
                        child_agent: agent_label,
                        status: "completed".to_string(),
                        summary: (!summary_str.is_empty()).then(|| summary_str.to_string()),
                        result_json: serde_json::to_string(&committed)
                            .unwrap_or_else(|_| "{}".to_string()),
                        finished_at_epoch_secs: crate::platform::clock::now_secs(),
                    },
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

    /// The admission entry for one queued message (stint 1285): classify a
    /// socket peer once, apply the request's policy, and dispatch with the
    /// typed origin. A refused request never reaches a handler.
    pub(crate) fn service_pane_ipc_message(
        &mut self,
        message: super::socket_caller::PaneIpcMessage,
    ) {
        use super::socket_caller::{Ingress, PaneIpcMessage};
        use super::socket_policy;
        use crate::broker::caller::RequestOrigin;
        match message {
            PaneIpcMessage::Admit {
                peer,
                frame,
                scope,
                reply,
            } => {
                let caller = self.classify_socket_peer(peer.as_ref());
                let admitted = socket_policy::admit(&caller, frame.policy()).and_then(|()| {
                    self.admit_assistant_stream(&caller, frame)?;
                    let dashboard = scope
                        .map(|workspace| self.admit_dashboard_workspace(&caller, &workspace))
                        .transpose()?;
                    Ok(super::socket_caller::StreamAdmission {
                        caller: caller.clone(),
                        dashboard,
                    })
                });
                if let Err(refusal) = &admitted {
                    socket_policy::trace_refusal(frame.as_str(), &caller, Some(frame.policy()), refusal);
                }
                if reply.send(admitted).is_err() {
                    log::debug!("socket_policy: {} connection left before admission", frame.as_str());
                }
            }
            PaneIpcMessage::Request {
                ingress: Ingress::Host,
                request,
            } => self.handle_pane_ipc_request(RequestOrigin::HostSystem, *request),
            PaneIpcMessage::Request {
                ingress: Ingress::Socket { peer, reply },
                request,
            } => {
                let caller = self.classify_socket_peer(peer.as_ref());
                let mut request = *request;
                let policy = socket_policy::socket_policy(&request);
                let admitted = policy
                    .clone()
                    .and_then(|policy| socket_policy::admit_request(&caller, &request, policy))
                    .and_then(|()| self.admit_assistant_socket_request(&caller, &mut request));
                match admitted {
                    Ok(()) => self.handle_pane_ipc_request(RequestOrigin::Socket(caller), request),
                    Err(refusal) => {
                        let operation = serde_json::to_value(&request)
                            .ok()
                            .and_then(|value| value["type"].as_str().map(str::to_string))
                            .unwrap_or_else(|| "unknown".to_string());
                        socket_policy::trace_refusal(&operation, &caller, policy.ok(), &refusal);
                        if let Some(reply) = reply {
                            write_json_response(&reply, refusal.reply());
                        }
                    }
                }
            }
        }
    }

    /// Handle one pane-IPC `HostRequest` from `origin`. Socket requests reach
    /// here only through [`Self::service_pane_ipc_message`]; host code (the
    /// palette, builtin views, plugin forwarding, the spawn queue) passes its
    /// own origin.
    pub(crate) fn handle_pane_ipc_request(
        &mut self,
        origin: crate::broker::caller::RequestOrigin,
        cmd: plexi_protocol::HostRequest,
    ) {
        self.sync_person_waits();
        match &cmd {
            plexi_protocol::HostRequest::SubmitAssistantTurn {
                text,
                request_id,
                response_file,
                pane_id,
                context_id,
                conversation_id,
                join_desktop,
                status_for,
                client,
                kind,
            } => {
                if pane_id.is_none() {
                    let _ = self.ensure_headless_assistant(*context_id);
                }
                let mut submitted = false;
                let mut failure = None;
                for window in &mut self.windows {
                    if context_id.is_some_and(|id| window.context_id != id) {
                        continue;
                    }
                    for (id, pane) in window.panes.iter_mut() {
                        if pane_id.is_some_and(|wanted| wanted != *id) {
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
                self.observe_permissions(&origin, "show", Some(pending_request_id), None, response_file);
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
                let workspace_error = super::context_scope::caller_scope_error(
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
                let request = super::file_open::FileOpenRequest {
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
                    super::secret_get::SecretAsk::workspace(*global, workspace_root.as_deref()),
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
                    super::secret_get::SecretAsk::workspace(*global, workspace_root.as_deref()),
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
                log::info!("pane_ipc: kind=agents_api op={op} caller={}", origin.class());
                // The agent mesh is enforced here, in the host, not only in
                // the CLI (stint 1285).
                if let Err(error) = super::agent_open::admit_agent_mesh_route("AgentsApi") {
                    crate::rpc::write_json_response(
                        response_file,
                        serde_json::json!({"ok": false, "error_code": "feature_unavailable", "error": error}),
                    );
                    return;
                }
                let caller = match self.agents_caller(&origin, payload) {
                    Ok(caller) => caller,
                    Err(error) => {
                        log::info!("agents_api: op={op} refused caller={}: {error}", origin.class());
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
                let assistant_context = origin.socket_caller()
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
                        log::info!("pane_result: valid result committed for pane_id={pane_id} turn={turn}");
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
                            write_response(response_file, &crate::host::pane_result::read_reply(found));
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
                    if *wait { state.settled() } else { state.latest() }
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
                        "conjoined_parent":self.conjoined_contexts.get(&context_id),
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
                    &cmd,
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
                if matches!(origin, crate::broker::caller::RequestOrigin::InjectedInput(_)) {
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
                                    expires_at: std::time::Instant::now()
                                        + crate::app::pane_wait::SEND_APPROVAL_WAIT_TIMEOUT,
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
                                    match super::key_str_to_pty_bytes(key) {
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
                                match super::drive_native_pane_key(&mut view_pane.runtime, key) {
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
                                && pane
                                    .as_view_mut()
                                    .is_some_and(|view| view.runtime.submit_on_focused_text_input_enter())
                            {
                                // Bare Enter parity with a live keypress
                                // (stint 1966): a view that submits from its
                                // focused field gets the key before the
                                // TextEdit can swallow it, as in dispatch.
                                let view_pane = pane.as_view_mut().expect("checked above");
                                match super::drive_native_pane_key(&mut view_pane.runtime, key) {
                                    Ok(disposition) => {
                                        log::info!(
                                            "pane_ipc: key_pane: pane {pane_id} Enter submitted from its focused TextInput (result={disposition:?})"
                                        );
                                        if disposition
                                            == crate::app::view_trait::KeyDisposition::Passthrough
                                        {
                                            passthrough_raw = super::key_str_to_egui_raw_input(key);
                                        }
                                        Ok(serde_json::json!({
                                            "ok": true,
                                            "disposition": "text_input_submit",
                                        }))
                                    }
                                    Err(e) => Err(e),
                                }
                            } else if pane.as_view_mut().is_some() && text_input_focused {
                                match super::key_str_to_egui_raw_input(key) {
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
                                match super::drive_native_pane_key(runtime, key) {
                                    Ok(disposition) => {
                                        let disposition_label = match disposition {
                                            crate::app::view_trait::KeyDisposition::Consumed => {
                                                "consumed"
                                            }
                                            crate::app::view_trait::KeyDisposition::Passthrough => {
                                                passthrough_raw =
                                                    super::key_str_to_egui_raw_input(key);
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
                let assistant = origin.socket_caller()
                    .and_then(|caller| self.assistant_socket_pane(caller))
                    .is_some();
                if assistant && !location.zip(click_abs).is_some_and(|(target, pos)| {
                    self.assistant_pointer_is_within_pane(*pane_id, target, &[pos])
                }) {
                    if let Some(path) = response_file {
                        write_json_response(path, serde_json::json!({
                            "ok": false,
                            "error_code": "permission_denied",
                            "error": "Click coordinates must be inside the visible target pane.",
                        }));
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
                        let Some((win_idx, tile_id)) = location
                        else {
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
                    let activation = view_pane.runtime.activate_node(&reference, response_file.as_deref())?;
                    // Focus is host input state: the field can only take it
                    // while its pane owns input. If the pane cannot take
                    // input, the focus request is withdrawn and refused.
                    if matches!(activation, Some(Activation::Focus(_))) && !self.pane_navigate(*pane_id) {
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
                match super::key_str_to_egui_raw_input(key) {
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
                        if let Some(rollup) = pane.as_terminal().and_then(|t| t.child_rollup.as_ref()) {
                            response["rollup"] = serde_json::json!(rollup);
                        }
                        if let Some(lines) = capture_lines {
                            response["capture"] = terminal_capture(pane, *pane_id, *lines, false, None);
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
                let approval_verb = super::plugin_call::is_approval_action(action);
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
                            if *state == plexi_protocol::AgentState::Completed
                                && !t.agent_completed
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
                            plexi_protocol::AgentState::NeedsYou | plexi_protocol::AgentState::Blocked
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
            plexi_protocol::HostRequest::GetAgentStates { response_file } => {
                log::info!("pane_ipc: kind=get_agent_states response_file={response_file:?}");
                self.refresh_agent_rollups();
                let states: Vec<serde_json::Value> = self
                    .windows
                    .iter()
                    .flat_map(|win| win.panes.values())
                    .filter_map(|pane| {
                        let mut state = serde_json::json!(pane.effective_agent()?);
                        if let Some(rollup) = pane.as_terminal().and_then(|t| t.child_rollup.as_ref()) {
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
                        let subject = super::agent_tools::UseSubject::from_origin(&origin)?;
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
            plexi_protocol::HostRequest::ListPermissions { response_file } => {
                log::info!("pane_ipc: kind=list_permissions response_file={response_file:?}");
                self.handle_list_permissions(&origin, response_file);
            }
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
                let payload = match self.open_named_agent(
                    name,
                    std::path::Path::new(cwd),
                    None,
                    &origin,
                ) {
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
                let payload = match self.new_named_agent_chat(
                    name,
                    std::path::Path::new(cwd),
                    None,
                    &origin,
                ) {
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
                if let Err(error) = super::agent_open::admit_agent_mesh_route("AgentReopen") {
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
                    Ok(caller) => {
                        self.reopen_agent_record(&record, subcontext.as_deref(), caller)
                    }
                    Err(error) => serde_json::json!({ "ok": false, "error": error }),
                };
                write_json_response(response_file, payload);
            }
            plexi_protocol::HostRequest::SpawnReceipt { response_file } => {
                // The reply stream is registered; the queue drain answers it,
                // or releases it once its client has gone.
                log::info!("spawn-queue: receipt connection held token={response_file:?}");
                self.spawn_receipts.insert(response_file.clone());
            }
            plexi_protocol::HostRequest::Wake => {
                // A wake may arrive just after the throttled idle poll. Drain
                // here, in this logic pass, without waiting for another event.
                log::info!("pane_ipc: kind=wake draining queued spawns");
                self.drain_spawn_queue();
            }
            plexi_protocol::HostRequest::ShutdownForRestart { response_file } => {
                self.queue_restart_shutdown(response_file);
            }
            plexi_protocol::HostRequest::Shutdown { response_file } => {
                // `update_preamble` checks live editors before accepting
                // the stop. Accepted stops reply from `exit_host`.
                if let Some(reply) = response_file {
                    // Every caller needs an answer to avoid a timeout followed
                    // by forced termination. Keep the first caller's token.
                    if self.quit_coordinator.stop_reply_pending()
                        || self.quit_coordinator.is_active()
                    {
                        log::info!(
                            "pane_ipc: shutdown refused while another quit is in progress"
                        );
                        write_json_response(
                            reply,
                            serde_json::json!({
                                "ok": false,
                                "error_code": "host_stop_in_progress",
                                "error": "The host is already handling a quit request",
                            }),
                        );
                        return;
                    }
                }
                log::info!(
                    "pane_ipc: kind=shutdown reply={} — queued for shutdown check",
                    response_file.is_some()
                );
                self.quit_coordinator
                    .queue_host_stop(response_file.clone(), false);
            }
            _ => {
                log::warn!("pane_ipc: unsupported command kind, dropping");
            }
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
            log::info!("permissions: inventory for a {} caller holds no rows", origin.class());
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

    /// Poll host-observed terminal activity for every terminal pane (1 Hz,
    /// called from the throttled block in the render loop). Working = a
    /// foreground process other than the shell holds the PTY (`tcgetpgrp`),
    /// Blocked = the shell exited, None = shell sitting at its prompt.
    ///
    /// The same pass synthesizes the host-observed half of the agent detector
    /// (`TerminalPane::observed_agent`): when a known agent binary is the PTY
    /// foreground-group leader, the pane's agent identity comes from the
    /// process name (or an interpreter's script argv) and its state from the
    /// PTY output settle. This covers both a hook-silent boot and a stale hook
    /// Idle that contradicts sustained fresh PTY activity.
    pub(super) fn tick_terminal_activity(&mut self) {
        use plexi_protocol::AgentState;
        let mut transitions = Vec::new();
        let mut departed_history = Vec::new();
        let mut exited_agents = Vec::new();
        let mut live_agents = Vec::new();
        let mut observed_dirty = false;
        for window in self.windows.iter_mut() {
            let context_name = self
                .router
                .iter()
                .find(|c| c.context_id == window.context_id)
                .map(|c| c.name.displayed().to_string())
                .unwrap_or_default();
            for (pane_id, pane) in window.panes.iter_mut() {
                let Some(t) = pane.as_terminal_mut() else {
                    continue;
                };
                if t.is_standby() {
                    continue;
                }
                let shell_pid = t.backend.child_pid();
                let fg = t.backend.foreground_pid();
                let children = crate::host::shell::pid_child_count(shell_pid);
                // The known agent leading the PTY foreground group, if any:
                // the detector's identity for this tick.
                let fg_agent = if t.exited {
                    None
                } else {
                    fg.filter(|fg| *fg != shell_pid as i32).and_then(|fg| {
                        match crate::host::shell::get_pid_agent_probe(fg as u32) {
                            crate::host::shell::AgentProcessProbe::Known(agent) => Some(agent),
                            crate::host::shell::AgentProcessProbe::UnsupportedInterpreter {
                                ..
                            }
                            | crate::host::shell::AgentProcessProbe::Unknown => None,
                        }
                    })
                };
                // What the pane shows before this tick. A tick publishes at
                // most one change to it, read after every input is updated.
                let shown_at_start = t.shown_agent().map(|a| (a.agent, a.state));
                let mut published = false;
                let new = if t.exited {
                    Some(AgentState::Blocked)
                } else {
                    // Two independent signals; either one means a command is
                    // running. fg pgid covers foreground jobs; the children
                    // check covers shells whose job-control behavior doesn't
                    // move the fg pgid, plus backgrounded servers.
                    // A failed child count is unknown, not "nothing running":
                    // keep the last observation until a count succeeds.
                    if fg.is_some_and(|fg| fg != shell_pid as i32) {
                        Some(AgentState::Working)
                    } else {
                        match &children {
                            Ok(n) => (*n > 0).then_some(AgentState::Working),
                            Err(_) => t.activity.clone(),
                        }
                    }
                };
                if let Some(launch) = t.agent_launch.clone() {
                    if t.observe_agent_launch(fg, &children, fg_agent) {
                        log::info!(
                            "agent launch: pane {pane_id} {:?} ended after {:?} (seen running: {})",
                            launch.kind,
                            launch.started.elapsed(),
                            launch.seen_running
                        );
                    } else if let Err(error) = &children {
                        log::info!(
                            "agent launch: pane {pane_id} children unknown ({error}); launch kept"
                        );
                    }
                }
                if new != t.activity {
                    log::info!(
                        "terminal activity: pane {} {:?} -> {:?} (shell_pid={}, fg_pgid={:?})",
                        pane_id,
                        t.activity,
                        new,
                        shell_pid,
                        fg
                    );
                    t.activity = new;
                }

                // OSC 7501 describes arbitrary programs. Its state can refine
                // an identified agent, but generic program activity is not
                // itself evidence of agent identity.
                let reported =
                    crate::program_status::reported_agent_state(*pane_id, &t.program_status)
                        .and_then(|mut report| {
                            let known = report.agent == "claude-code"
                                || crate::host::shell::known_agent_process(&report.agent).is_some();
                            let identity = t
                                .agent
                                .as_ref()
                                .map(|a| a.agent.as_str())
                                .or_else(|| t.observed_agent.as_ref().map(|a| a.agent.as_str()))
                                .or(t.agent_harness.as_deref())
                                .or(t.agent_role.as_deref())
                                .or_else(|| t.reported_7501.as_ref().map(|a| a.agent.as_str()));
                            if !known && identity.is_none() {
                                return None;
                            }
                            if !known {
                                report.agent = identity.unwrap_or_default().to_owned();
                            }
                            Some(report)
                        });
                let reported_changed = match (&t.reported_7501, &reported) {
                    (None, None) => false,
                    (Some(a), Some(b)) => {
                        a.agent != b.agent || a.state != b.state || a.detail != b.detail
                    }
                    _ => true,
                };
                if reported_changed {
                    log::info!(
                        "program_status: pane {} agent {:?} -> {:?}",
                        pane_id,
                        t.reported_7501
                            .as_ref()
                            .map(|a| (&a.agent, &a.state, &a.detail)),
                        reported.as_ref().map(|a| (&a.agent, &a.state, &a.detail)),
                    );
                    if let Some(agent) = &reported {
                        transitions.push((*pane_id, agent.clone()));
                        published = true;
                    }
                    t.set_reported_7501(reported);
                    observed_dirty = true;
                }

                let observed = if t.exited {
                    None
                } else {
                    fg_agent.map(|agent| {
                        // A TUI that has stopped redrawing on its own is
                        // sitting at its prompt; host-induced repaints
                        // (a committed resize) do not count (stints 1231, 1438).
                        plexi_protocol::PaneAgentState {
                            pane_id: *pane_id,
                            state: t.observed_output_state(std::time::Instant::now()),
                            agent: t.agent_role.clone().unwrap_or_else(|| agent.to_string()),
                            detail: None,
                            session_id: None,
                        }
                    })
                };
                // A shell can regain the foreground while its agent is suspended.
                // Keep tracking that process until the kernel confirms its exit.
                let departed = if let Some((pid, agent)) = fg.zip(observed.as_ref()) {
                    if let Some(process) = ObservedAgentProcess::new(pid as u32, &agent.agent) {
                        t.last_observed_agent = Some(process);
                    }
                    live_agents.push(*pane_id);
                    None
                } else if !t.exited
                    && t.last_observed_agent
                        .as_ref()
                        .is_some_and(ObservedAgentProcess::has_exited)
                {
                    t.last_observed_agent.take()
                } else {
                    None
                };
                if let Some(departed) = departed {
                    exited_agents.push(*pane_id);
                    let hand_launched = t.parent_pane_id.is_none()
                        && t.is_desktop_granted()
                        && !t
                            .spawned_by
                            .as_deref()
                            .is_some_and(|s| s.starts_with("agent:") || s.starts_with("team:"))
                        && !self
                            .pane_results
                            .get(pane_id)
                            .is_some_and(|r| r.schema.is_some())
                        && !self
                            .team_runs
                            .iter()
                            .any(|run| run.members.iter().any(|(id, _)| id == pane_id));
                    if t.agent.as_ref().is_some_and(|hook| {
                        hook.state == AgentState::Idle && hook.agent == departed.name
                    }) && hand_launched
                    {
                        if let Some(record) = t.build_history_record(
                            window.context_id,
                            &context_name,
                            window.path.clone(),
                        ) {
                            departed_history.push(record);
                        }
                        t.agent = None;
                        t.agent_reported_at = None;
                        t.agent_harness = None;
                        t.agent_role = None;
                        t.claude_memory = None;
                        t.definition_source = None;
                        t.agent_session_id = None;
                        t.set_reported_7501(None);
                        log::info!("observed agent: pane {pane_id} agent process exited; cleared idle hand-launched agent");
                        observed_dirty = true;
                    } else if let Some(hook) = t.agent.as_mut().filter(|hook| {
                        matches!(
                            hook.state,
                            AgentState::Working | AgentState::Blocked | AgentState::NeedsYou
                        ) && hook.agent == departed.name
                    }) {
                        if matches!(hook.state, AgentState::Blocked | AgentState::NeedsYou) {
                            hook.detail = None;
                            t.last_blocked_reason = None;
                        }
                        hook.state = AgentState::Interrupted;
                        log::info!(
                            "observed agent: pane {pane_id} agent process exited; marking {:?}",
                            hook.state
                        );
                        transitions.push((*pane_id, hook.clone()));
                        published = true;
                        observed_dirty = true;
                    }
                }
                let was_stale_idle_fallback = t.agent.as_ref().is_some_and(|hook| {
                    hook.state == AgentState::Idle
                        && t.agent_reported_at.is_some_and(|reported| {
                            reported.elapsed() >= crate::host::pane::HOOK_AGENT_FRESHNESS
                        })
                        && t.observed_agent.as_ref().is_some_and(|observed| {
                            observed.agent == hook.agent && observed.state == AgentState::Working
                        })
                });
                let is_stale_idle_fallback = t.agent.as_ref().is_some_and(|hook| {
                    hook.state == AgentState::Idle
                        && t.agent_reported_at.is_some_and(|reported| {
                            reported.elapsed() >= crate::host::pane::HOOK_AGENT_FRESHNESS
                        })
                        && observed.as_ref().is_some_and(|observed| {
                            observed.agent == hook.agent && observed.state == AgentState::Working
                        })
                });
                let changed = match (&t.observed_agent, &observed) {
                    (None, None) => false,
                    (Some(a), Some(b)) => a.agent != b.agent || a.state != b.state,
                    _ => true,
                };
                if changed {
                    let identity_changed = t.observed_agent.as_ref().map(|a| &a.agent)
                        != observed.as_ref().map(|a| &a.agent);
                    let previous = t
                        .observed_agent
                        .as_ref()
                        .map(|a| (a.agent.clone(), a.state.clone()));
                    let next = observed
                        .as_ref()
                        .map(|a| (a.agent.clone(), a.state.clone()));
                    let shown_changed = t.set_observed_agent(observed.clone());
                    // A guess the pane does not show (a fresh hook or an OSC 7501
                    // report outranks it) publishes nothing and saves nothing:
                    // it would only churn the lifecycle stream and the workspace.
                    if shown_changed || identity_changed {
                        log::info!(
                            "observed agent: pane {pane_id} {previous:?} -> {next:?} (fg_pgid={fg:?})"
                        );
                        if is_stale_idle_fallback && !was_stale_idle_fallback {
                            log::info!(
                                "observed agent: pane {pane_id} stale hook idle yielded to corroborated working"
                            );
                        } else if was_stale_idle_fallback && !is_stale_idle_fallback {
                            log::info!(
                                "observed agent: pane {pane_id} corroborated working settled; returning to hook idle"
                            );
                        }
                        observed_dirty = true;
                    } else {
                        log::debug!(
                            "observed agent: pane {pane_id} {previous:?} -> {next:?} outranked; not shown"
                        );
                    }
                }
                // A cleared report or a changed observation hands the pane to
                // whatever it shows now: publish that once, from the state at
                // the end of the tick, never a value read before the
                // observation updated (stint 1508). An agent that left shows
                // nothing, so nothing is published for it.
                let shown_now = t.shown_agent();
                if !published
                    && shown_now
                        .as_ref()
                        .map(|a| (a.agent.clone(), a.state.clone()))
                        != shown_at_start
                {
                    if let Some(shown) = shown_now {
                        transitions.push((*pane_id, shown));
                    }
                }
            }
        }
        for pane_id in exited_agents {
            self.withdraw_exited_agent_attention(pane_id);
        }
        for record in departed_history {
            if let Err(error) = crate::workspace::append_agent_history(&record) {
                log::warn!(
                    "agent_history: failed to append departed run for pane {}: {error}",
                    record.pane_id
                );
            }
            self.fleet_history.borrow_mut().push(record);
        }
        if observed_dirty {
            self.mark_workspace_dirty();
        }
        for pane_id in live_agents {
            self.note_agent_relaunched(pane_id);
        }
        for (pane_id, agent) in transitions {
            self.emit_observed_agent_transition(pane_id, &agent);
            if agent.state == AgentState::Idle {
                self.flush_pending_child_results_if_idle(pane_id);
            }
        }
    }

    pub(crate) fn tick_scheduler(&mut self) {
        if self.config.core_only.unwrap_or(false) {
            if !self.scheduler.core_only_logged {
                log::info!("scheduler: {}", crate::app::core_only::routines_suspended());
                self.scheduler.core_only_logged = true;
            }
            return;
        }
        if !crate::release::feature_enabled(crate::release::ReleaseFeature::Routines) {
            if !self.scheduler.disabled_file_logged
                && self.router.iter().any(|ctx| {
                    ctx.root
                        .join(crate::host::scheduler::routines_file())
                        .is_file()
                })
            {
                log::info!("scheduler: routines are disabled; routines.toml ignored");
                self.scheduler.disabled_file_logged = true;
            }
            return;
        }

        // Load routines from every context root
        let roots: Vec<std::path::PathBuf> =
            self.router.iter().map(|ctx| ctx.root.clone()).collect();
        for root in &roots {
            let failures = self.scheduler.load_from_root(root);
            for f in failures {
                self.notify_routine_issue(root, &f.title, &f.body);
            }
        }

        let now = chrono::Local::now();
        let due = self.scheduler.due_routines(now);
        for idx in due {
            let (name, command, context_name, ephemeral, source_root) = {
                let entry = &self.scheduler.entries[idx];
                (
                    entry.routine.name.clone(),
                    entry.routine.command.clone(),
                    entry.routine.context.clone(),
                    entry.routine.ephemeral,
                    entry.source_root.clone(),
                )
            };

            // Overlap guard: while the previous run's pane is alive (exists
            // and its PTY child has not exited), skip — never stack panes.
            // Ephemeral panes free the routine when the command exits (the
            // pane auto-closes); a non-ephemeral pane frees it when its shell
            // session ends or the pane is closed — an exited "[process
            // exited]" placeholder never holds a routine hostage. The skip
            // does NOT stamp last_fire, so the routine fires on the next
            // tick after the run ends rather than waiting a full interval.
            if let Some(run) = self.scheduler.live_run(&source_root, &name) {
                let pane_id = run.pane_id;
                let skip_notified = run.skip_notified;
                if self.routine_run_is_alive(pane_id) {
                    log::info!(
                        "scheduler: routine '{name}' skipped — previous run's pane {pane_id} is still open"
                    );
                    if !skip_notified {
                        self.notify_routine_issue(
                            &source_root,
                            &format!("Routine '{name}' skipped"),
                            &format!(
                                "The previous run's pane ({pane_id}) is still running; the routine fires again once it exits or the pane is closed."
                            ),
                        );
                        self.scheduler.mark_skip_notified(&source_root, &name);
                    }
                    continue;
                }
                // Run ended (PTY child exited, or the pane vanished through a
                // path that skipped the close hook) — reap and fall through
                // to fire.
                self.scheduler.reap_run(&source_root, &name);
            }

            self.scheduler.mark_fired(idx, now);
            if let Some(pane_id) =
                self.fire_routine(&name, &command, &context_name, ephemeral, &source_root)
            {
                self.scheduler.register_run(&source_root, &name, pane_id);
                let root_key = source_root.display();
                self.scheduler
                    .clear_failure(&format!("{root_key}|{name}|context-missing"));
                self.scheduler
                    .clear_failure(&format!("{root_key}|{name}|spawn-failed"));
            }
        }
    }

    /// True while a routine run's pane exists and its PTY child has not
    /// exited. Liveness is this kernel fact (`PtyEvent::Exit` → `t.exited`)
    /// and never the `activity` sampler: activity is a UI affordance whose
    /// heuristics (fg pgid, child scan) go blind when the shell
    /// exec-optimises a bare command into itself — an ephemeral run's
    /// `zsh -c "sleep 30"` IS the sleep, has no children, and never moves
    /// the fg pgid, so sampling it read live runs as finished and stacked
    /// panes without bound.
    fn routine_run_is_alive(&self, pane_id: u64) -> bool {
        self.windows.iter().any(|w| {
            w.panes
                .get(&pane_id)
                .is_some_and(|p| p.as_terminal().is_some_and(|t| !t.exited))
        })
    }

    /// Surface a routine problem as a user-visible notification, scoped to the
    /// context that owns the routine's workspace root (global when no context
    /// matches). Routed through the single notification choke point.
    fn notify_routine_issue(&mut self, source_root: &std::path::Path, title: &str, body: &str) {
        let ctx_id = self
            .router
            .iter()
            .find(|c| c.root.as_path() == source_root)
            .map(|c| c.context_id);
        let (scope, source_context_id) = match ctx_id {
            Some(id) => (plexi_protocol::NotifyScope::Context, id),
            None => (plexi_protocol::NotifyScope::Global, 0),
        };
        let queued = self.enqueue_notification(
            crate::app::notifications::NotifySource::HostInternal,
            crate::app::notifications::PendingNotification {
                notify_id: crate::app::notifications::new_notify_id("routine"),
                source_context_id,
                title: title.to_string(),
                body: body.to_string(),
                scope,
                ..Default::default()
            },
        );
        log::info!(
            "scheduler: routine notification queued={queued} title_chars={} body_chars={}",
            title.chars().count(),
            body.chars().count()
        );
    }

    /// The pane a context-targeted terminal spawn splits beside: the first
    /// window of `context_id`, and that window's focused pane (or tree root).
    /// `None` when the context has no window or the window has no pane —
    /// nothing to split, so the spawn fails rather than landing elsewhere.
    /// Shared by the scheduler's `fire_routine` and the `context_name` spawn
    /// path (`plexi routine run`), so both doors target identically.
    pub(crate) fn context_spawn_target(
        &self,
        context_id: u64,
    ) -> Option<(usize, egui_tiles::TileId)> {
        let win_idx = self
            .windows
            .iter()
            .position(|w| w.context_id == context_id)?;
        let win = &self.windows[win_idx];
        let tile = win.focused_pane.or(win.tree.root)?;
        Some((win_idx, tile))
    }

    /// Fire a routine into its target context. Returns the spawned pane id,
    /// or `None` when the routine could not run (missing context, spawn
    /// failure) — both surfaced as notifications on transition into the
    /// failure state.
    pub(crate) fn fire_routine(
        &mut self,
        name: &str,
        command: &str,
        context_name: &str,
        ephemeral: bool,
        source_root: &std::path::Path,
    ) -> Option<u64> {
        log::info!(
            "scheduler: routine '{}' fired context='{}' ephemeral={}",
            name,
            context_name,
            ephemeral
        );

        // Find target context index. A named context is a *target*, not a
        // gate: the routine fires into it regardless of which context is
        // active, and is skipped only when no context by that name exists.
        let target_ctx_idx = if context_name.is_empty() {
            self.router.active_idx()
        } else {
            match self.router.position(|c| c.name == context_name) {
                Some(idx) => idx,
                None => {
                    log::warn!(
                        "scheduler: routine '{}' — context '{}' not found, skipping",
                        name,
                        context_name
                    );
                    let key = format!("{}|{name}|context-missing", source_root.display());
                    if self.scheduler.note_failure(key) {
                        self.notify_routine_issue(
                            source_root,
                            &format!("Routine '{name}' skipped"),
                            &format!(
                                "Context '{context_name}' does not exist — the routine cannot fire until it does."
                            ),
                        );
                    }
                    return None;
                }
            }
        };

        // Explicit-target spawn: never steer through router.set_active /
        // active_window — the target is a parameter, not ambient focus state
        // (stint 0574; "Don't switch global state to thread data" trap).
        let target_ctx_id = self.router.get(target_ctx_idx).context_id;
        let cwd = Some(self.router.get(target_ctx_idx).root.clone());
        let spawned = self
            .context_spawn_target(target_ctx_id)
            .and_then(|(win, tile)| {
                let context = self.pane_context_env_for_window(win);
                // The scheduler is the spawner: system provenance from the start.
                let launch = self.terminal_launch(
                    crate::broker::pane_authority::GrantSource::HostSystem,
                    context,
                    cwd,
                    Some(crate::pane_ops::construct::LaunchCommand {
                        command: command.to_string(),
                        close_on_exit: ephemeral,
                    }),
                );
                // vertical=true → side-by-side, matching the previous
                // split_focused(false, ..) behavior (its LinearDir is inverted).
                self.spawn_terminal_pane_at(
                    crate::pane_ops::create::SplitPlacement {
                        win_idx: win,
                        target_tile: tile,
                        vertical: true,
                        new_pane_first: false,
                        keep_focus: false,
                    },
                    launch,
                )
                .map_err(|error| log::warn!("scheduler: routine '{name}' pane: {error}"))
                .ok()
            });

        if let Some(pid) = spawned {
            self.record_pane_provenance(pid);
        }
        if spawned.is_none() {
            log::warn!("scheduler: routine '{name}' — failed to spawn a pane");
            let key = format!("{}|{name}|spawn-failed", source_root.display());
            if self.scheduler.note_failure(key) {
                self.notify_routine_issue(
                    source_root,
                    &format!("Routine '{name}' failed"),
                    "Could not spawn a pane for the routine's command.",
                );
            }
        }
        spawned
    }

    pub(super) fn drain_spawn_queue(&mut self) {
        const STALE_SPAWN_WARN_SECS: u64 = 60;
        // A CLI that opened a spawn receipt and then failed to queue its
        // request has gone; its receipt stream is released here.
        self.spawn_receipts
            .retain(|token| !crate::rpc::ReplyRegistry::release_if_disconnected(token));
        let queue_dir = crate::config::config_dir().join("spawn-queue");
        let Ok(entries) = std::fs::read_dir(&queue_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Err(e) = std::fs::remove_file(&path) {
                log::error!("spawn-queue: failed to remove spawn file {path:?}: {e}");
                continue;
            }
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) else {
                continue;
            };
            let type_id = val["type_id"].as_str().unwrap_or("").to_string();
            let path_target = val["path"].as_str().map(str::to_string);
            let args: Vec<String> = val["args"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let request = plexi_protocol::HostRequest::SpawnPane {
                type_id,
                layout: val["layout"].as_str().map(str::to_string),
                args,
                from_pane_id: None,
                request_id: None,
                response_file: val["response_file"].as_str().map(str::to_string),
                ephemeral: val["ephemeral"].as_bool().unwrap_or(false),
                cwd: val["cwd"].as_str().map(str::to_string),
                no_focus: val["no_focus"].as_bool().unwrap_or(false),
                path: path_target,
                workspace_root: val["workspace_root"].as_str().map(str::to_string),
                target_context: val["target_context"].as_u64(),
                context_name: val["context_name"].as_str().map(str::to_string),
                name: val["name"].as_str().map(str::to_string),
                // Never from the queue: an agent boot owes its caller a reply
                // on a response file, and a queued spawn has no live caller.
                // `pane new --agent` requires PLEXI_SOCKET for this reason.
                agent: None,
                boot_timeout_secs: None,
                worktree: val["worktree"].as_str().map(str::to_string),
                result_schema: val.get("result_schema").cloned().filter(|v| !v.is_null()),
            };
            let Ok(spec) = crate::app::launch_spec::PaneLaunchSpec::from_spawn_pane(
                &request,
                crate::broker::caller::RequestOrigin::SpawnQueue,
            ) else {
                log::warn!("spawn-queue: invalid spawn request, skipping");
                continue;
            };
            let origin = val["origin"].as_str().unwrap_or("unknown");
            let age_secs = spawn_file_age_secs(
                val["queued_at_ms"].as_u64(),
                crate::platform::clock::now_millis() as u64,
            );
            // A spawn file older than the queue's promised ~1 s pickup was
            // written while this host was not servicing — surface who queued
            // it and how long it sat, so a late-materializing pane is
            // attributable instead of a silent surprise (stint 0532).
            if let Some(age) = age_secs.filter(|a| *a > STALE_SPAWN_WARN_SECS) {
                log::warn!(
                    "spawn-queue: draining stale spawn file queued {age}s ago (origin={origin}) — request predates this host servicing the queue"
                );
            }
            log::info!(
                "spawn-queue: launching target={} origin={origin} age_secs={age_secs:?} layout={:?} argc={} ephemeral={} no_focus={} cwd={:?} workspace_root={:?}",
                spec.target_for_log(),
                spec.layout,
                spec.args.len(),
                spec.ephemeral,
                spec.no_focus,
                spec.cwd,
                spec.workspace_root
            );
            self.handle_pane_ipc_request(crate::broker::caller::RequestOrigin::SpawnQueue, request);
        }
    }

    /// Service every WASM Python pane's external I/O from the logic pass.
    /// `LivePythonPane::ui` also drains, but eframe skips `App::ui` entirely
    /// while the window is hidden — a drain that lives only in the paint path
    /// wedges whenever the pane is idle or the window is occluded (CLAUDE.md
    /// trap; the MCP handshake stall this fixes is documented on
    /// `LivePythonPane::service_external_io`).
    pub(super) fn service_python_pane_runtimes(&mut self, ctx: &egui::Context) {
        for win in &mut self.windows {
            for pane in win.panes.values_mut() {
                if let Some(app) = pane.as_view_mut() {
                    if let crate::host::pane::ViewRuntime::Python(python) = &mut app.runtime {
                        python.service_external_io(ctx);
                    }
                }
            }
        }
    }

    pub(super) fn drain_pty_events(&mut self) {
        self.observe_pane_spawns();
        let mut panes_to_close: Vec<u64> = Vec::new();
        let mut panes_with_output: std::collections::BTreeSet<u64> =
            std::collections::BTreeSet::new();

        while let Ok((id, event)) = self.pty_event_rx.try_recv() {
            // Every event on this channel — `Wakeup` above all, which fires
            // whenever the terminal processes new PTY output — is evidence the
            // pane is still producing. `pane send --submit` waits for a quiet
            // window in this stamp before it presses Enter, so it must be taken
            // for the whole event stream, not the two variants matched below.
            if let Some(term) = self
                .windows
                .iter_mut()
                .find_map(|win| win.panes.get_mut(&id))
                .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
            {
                // Every event stamps send --submit settling; whether it is agent
                // activity is decided once the batch is drained, from the screen.
                term.stamp_pty_event(std::time::Instant::now());
                panes_with_output.insert(id);
            }
            match &event {
                PtyEvent::Exit(pty_status) => {
                    // A report or result the process sent before it ended was
                    // queued before its acknowledgement, so it is here by now
                    // and is served first.
                    self.drain_pane_cmd_channel();
                    let status = ExitStatus::from(*pty_status);
                    let mut newly_exited = false;
                    let subcontext_ids: std::collections::HashSet<u64> = self
                        .router
                        .iter()
                        .filter(|c| c.parent_id.is_some())
                        .map(|c| c.context_id)
                        .collect();
                    for win in &mut self.windows {
                        let is_subcontext = subcontext_ids.contains(&win.context_id);
                        if let Some(pane) = win.panes.get_mut(&id) {
                            let covered = pane.as_terminal().is_none();
                            if let Some(t) = pane.terminal_incarnation_mut() {
                                newly_exited = !t.exited;
                                let (prior_agent_state, prior_agent_detail) =
                                    t.effective_agent_state();
                                t.exited = true;
                                t.exit_status = Some(status);
                                t.program_status
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .on_process_exit();
                                let is_agent_or_subcontext = is_subcontext
                                    || t.parent_pane_id.is_some()
                                    || t.agent_harness.is_some()
                                    || t.agent_role.is_some();
                                log::info!(
                                    "pty: pane {id} process exited status={status:?} ephemeral={} is_agent_or_subcontext={is_agent_or_subcontext}",
                                    t.ephemeral
                                );
                                if newly_exited && t.is_agent_pane() {
                                    let (state, detail) = t.effective_agent_state();
                                    if (prior_agent_state != state || prior_agent_detail != detail)
                                        && state == plexi_protocol::AgentState::Failed
                                        && detail.as_deref() == Some(status.summary().as_str())
                                    {
                                        log::info!("agents: pane {id} effective state overridden to Failed on {}", status.summary());
                                    }
                                }
                                // Stint 0765 / 0802: ephemeral agent/sub-context panes only
                                // self-close on clean exit (0); non-zero or signal-terminated
                                // crashes stay open in Error state for debugging and prevent
                                // `collapse_subcontext_if_empty` from hiding the failed run.
                                if t.ephemeral {
                                    if covered {
                                        // Closing the slot would take the person's overlay with it.
                                        log::info!("pty: pane {id} exited under an overlay; its exit rule waits for the overlay to close");
                                    } else if status.is_failure() && is_agent_or_subcontext {
                                        t.agent = None;
                                        t.observed_agent = None;
                                        log::info!(
                                            "pty: retaining ephemeral pane {id} open after non-zero exit ({status:?})"
                                        );
                                    } else {
                                        panes_to_close.push(id);
                                    }
                                }
                            }
                            break;
                        }
                    }
                    if newly_exited {
                        self.withdraw_exited_agent_attention(id);
                        self.emit_pane_lifecycle(id, PaneLifecycleEvent::Exited { status });
                    }
                }
                PtyEvent::Title(title) => {
                    if let Some(cmd) = title.strip_prefix("plexi:") {
                        match cmd {
                            "close" => panes_to_close.push(id),
                            _ => log::debug!(
                                "pty: unknown plexi command chars={}",
                                cmd.chars().count()
                            ),
                        }
                    } else {
                        let title_trimmed = title.trim();
                        let osc_enabled = self.config.osc_pane_title_enabled();
                        for win in &mut self.windows {
                            if let Some(pane) = win.panes.get_mut(&id) {
                                if let Some(t) = pane.as_terminal_mut() {
                                    // Always track the raw OSC 2 title for event logging,
                                    // independent of osc_enabled and name_locked.
                                    t.pty_title = if title_trimmed.is_empty() {
                                        None
                                    } else {
                                        Some(title_trimmed.to_string())
                                    };
                                    if osc_enabled {
                                        if t.name_locked || t.agent_role.is_some() {
                                            log::debug!(
                                                "osc_title: pane {id} name locked or agent pane, skipping"
                                            );
                                        } else {
                                            let is_empty = title_trimmed.is_empty();
                                            let already_matches = match &t.name {
                                                None => is_empty,
                                                Some(curr) => !is_empty && curr == title_trimmed,
                                            };
                                            if !already_matches {
                                                let had_placeholder = t.placeholder_title.is_some();
                                                t.name = if is_empty {
                                                    None
                                                } else {
                                                    Some(title_trimmed.to_string())
                                                };
                                                log::info!(
                                                    "osc_title: pane={id} title_chars={} placeholder_present={had_placeholder}",
                                                    title_trimmed.chars().count()
                                                );
                                            }
                                        }
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // One screen read per pane per drain: output that left the text on
        // screen as it was (a timer repaint) is not agent activity.
        let now = std::time::Instant::now();
        for pane_id in panes_with_output {
            if let Some(term) = self
                .windows
                .iter_mut()
                .find_map(|win| win.panes.get_mut(&pane_id))
                .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
            {
                term.observe_screen_change(now);
            }
        }
        // The parent hears of an exit before an ephemeral pane is closed.
        self.notify_parents_of_child_states();
        for pane_id in panes_to_close {
            self.close_pane_by_id(pane_id);
        }
        self.refresh_portal_context_states();
    }

    /// Apply an inline pane name immediately after spawn. Sets `name_locked` so
    /// OSC title sequences don't overwrite the explicit label.
    pub(crate) fn apply_inline_pane_name(&mut self, pane_id: u64, pane_name: &str) {
        log::info!("pane_ipc: spawn_pane: applying inline name={pane_name:?} to pane_id={pane_id}");
        for win in &mut self.windows {
            if let Some(pane) = win.panes.get_mut(&pane_id) {
                if let Some(t) = pane.as_terminal_mut() {
                    t.name_locked = true;
                    t.name = Some(pane_name.to_string());
                    return;
                }
            }
        }
        log::warn!(
            "pane_ipc: spawn_pane: could not apply name to pane_id={pane_id} (not found or not a terminal)"
        );
    }

    /// Resolve the repository anchor directory for a `plexi pane new --worktree`
    /// request: explicit `--cwd` wins, then named-context root, then the calling
    /// pane's repo root / cwd / context root, then the active window's focused
    /// pane or active context root.
    pub(crate) fn resolve_worktree_anchor(
        &self,
        spec: &crate::app::launch_spec::PaneLaunchSpec,
    ) -> std::path::PathBuf {
        if let Some(ref cwd) = spec.cwd {
            return cwd.clone();
        }
        if let Some(ctx_name) = spec.context_name.as_deref().filter(|c| !c.is_empty()) {
            if let Some(ctx) = self.router.iter().find(|c| c.name == ctx_name) {
                return ctx.root.clone();
            }
        }
        if let Some(from_id) = spec.from_pane_id {
            if let Some(wt) = self.pane_worktrees.get(&from_id) {
                return wt.repo_root.clone();
            }
            if let Some((win_idx, tile)) = self.find_pane_in_any_window(from_id) {
                if let Some(cwd) = self.windows[win_idx].get_focused_pane_cwd(tile) {
                    return cwd;
                }
                let ctx_id = self.windows[win_idx].context_id;
                if let Some(ctx) = self.router.iter().find(|c| c.context_id == ctx_id) {
                    return ctx.root.clone();
                }
            }
        }
        let active = self.active_window;
        if let Some(win) = self.windows.get(active) {
            if let Some(tile) = win.focused_pane.or(win.tree.root) {
                if let Some(egui_tiles::Tile::Pane(pid)) = win.tree.tiles.get(tile) {
                    if let Some(wt) = self.pane_worktrees.get(pid) {
                        return wt.repo_root.clone();
                    }
                }
                if let Some(cwd) = win.get_focused_pane_cwd(tile) {
                    return cwd;
                }
            }
            let ctx_id = win.context_id;
            if let Some(ctx) = self.router.iter().find(|c| c.context_id == ctx_id) {
                return ctx.root.clone();
            }
        }
        self.router.active().root.clone()
    }
}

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

/// Age of a spawn-queue file in whole seconds, from its `queued_at_ms` stamp.
/// `None` when the file predates the stamp (written by an older CLI) or the
/// clock went backwards.
fn spawn_file_age_secs(queued_at_ms: Option<u64>, now_ms: u64) -> Option<u64> {
    queued_at_ms
        .and_then(|q| now_ms.checked_sub(q))
        .map(|ms| ms / 1000)
}

#[cfg(test)]
mod subscription_tests {
    use super::*;
    use crate::broker::{principal::Principal, ActorType};
    use crate::host::event_subscriptions::{
        HostSubscribeReply, HostSubscribeRequest, HostSubscriptionService, SubscriberAuthority,
    };
    use crate::host::pane_lifecycle::{PUBLISHER, STREAM};
    use crate::host::plugin_timeline::{AdmittedScope, PluginTimeline};
    use plexi_protocol::{PayloadMode, TriggerMode};
    use crate::testing::HostHarness;
    use std::sync::{mpsc, Arc, Mutex};

    #[test]
    fn parent_lifecycle_grant_covers_only_its_child() {
        let mut h = HostHarness::new();
        let parent = h.add_focused_terminal();
        let child = h.add_focused_terminal();
        let unrelated = h.add_focused_terminal();
        let authority = h.app.pane_authority(parent).unwrap();
        let principal = authority.principal();
        h.app.windows[0]
            .panes
            .get_mut(&child)
            .unwrap()
            .as_terminal_mut()
            .unwrap()
            .parent_owner = Some(principal.clone());

        let timeline = Arc::new(Mutex::new(PluginTimeline::default()));
        h.app.host_subscriptions =
            HostSubscriptionService::new(&crate::config::config_dir(), Arc::clone(&timeline));
        let context = h.app.windows[0].context_id;
        let emit = |pane| {
            timeline
                .lock()
                .unwrap()
                .record_pane_lifecycle(context, pane, &PaneLifecycleEvent::Spawned)
                .unwrap();
        };
        emit(child);
        let workspace = authority.scope().workspace_root;
        let subscribe = |app: &mut PlexiApp, pane: Option<u64>, subscriber: &str| {
            let (reply, rx) = mpsc::sync_channel(1);
            app.admit_subscribe_request(HostSubscribeRequest {
                publisher_plugin_id: PUBLISHER.into(),
                event_names: vec![STREAM.into()],
                payload_mode: PayloadMode::Full,
                trigger_mode: TriggerMode::Conversation,
                resource_id: pane.map(|id| id.to_string()),
                from_pane_id: Some(parent),
                subscriber_override: Some(subscriber.into()),
                principal: Principal::Pane(principal.clone()),
                workspace_root_override: Some(workspace.clone()),
                subscriber_authority: SubscriberAuthority::Pane(AdmittedScope::of(&authority)),
                context_id_override: Some(context),
                socket_caller: None,
                cancelled: None,
                reply,
            });
            rx
        };
        let child_reply = subscribe(&mut h.app, Some(child), "watch-child");
        assert!(matches!(
            child_reply.try_recv(),
            Ok(HostSubscribeReply::Ok { .. })
        ));
        assert!(h.app.pending_event_consents.is_empty());
        let unrelated_reply = subscribe(&mut h.app, Some(unrelated), "watch-unrelated");
        let all_reply = subscribe(&mut h.app, None, "watch-all");
        emit(unrelated);
        emit(child);
        let mut timeline = timeline.lock().unwrap();
        assert_eq!(
            timeline
                .take_deliveries_for(ActorType::Pane, "watch-child")
                .len(),
            1
        );
        assert!(
            timeline
                .take_deliveries_for(ActorType::Pane, "watch-unrelated")
                .is_empty(),
            "the child's grant delivered an unrelated pane's event"
        );
        assert!(timeline
            .take_deliveries_for(ActorType::Pane, "watch-all")
            .is_empty());
        assert_eq!(h.app.pending_event_consents.len(), 2);
        assert!(matches!(
            unrelated_reply.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert!(matches!(
            all_reply.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    /// The timeline is process-global and shared by parallel tests, so the
    /// other context is one no test declares a stream in.
    const UNUSED_CONTEXT: u64 = u64::MAX - 1840;

    fn pane_watch(
        app: &mut PlexiApp,
        authority: &std::sync::Arc<crate::broker::pane_authority::LivePaneAuthority>,
        watcher: u64,
        target: u64,
        context: Option<u64>,
    ) -> mpsc::Receiver<HostSubscribeReply> {
        let (reply, rx) = mpsc::sync_channel(1);
        app.admit_subscribe_request(HostSubscribeRequest {
            publisher_plugin_id: PUBLISHER.into(),
            event_names: vec![STREAM.into()],
            payload_mode: PayloadMode::Full,
            trigger_mode: TriggerMode::Conversation,
            resource_id: Some(target.to_string()),
            from_pane_id: Some(watcher),
            subscriber_override: Some(format!("watch-{target}")),
            principal: Principal::Pane(authority.principal()),
            workspace_root_override: Some(authority.scope().workspace_root),
            subscriber_authority: SubscriberAuthority::Pane(AdmittedScope::of(authority)),
            context_id_override: context,
            socket_caller: None,
            cancelled: None,
            reply,
        });
        rx
    }

    /// Stint 1840: an in-pane wait on a pane of its own context reaches the
    /// broker (consent pending, no grant assumed); a pane with no grant on a
    /// pane of another context is refused outright.
    #[test]
    fn an_in_pane_wait_reaches_the_broker_and_another_contexts_pane_is_refused() {
        let mut h = HostHarness::new();
        let watcher = h.add_focused_terminal();
        let sibling = h.add_focused_terminal();
        h.app.observe_pane_spawns();
        let authority = h.app.pane_authority(watcher).unwrap();
        let context = h.app.windows[0].context_id;

        let own = pane_watch(&mut h.app, &authority, watcher, sibling, Some(context));
        assert!(
            matches!(own.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "an own-context wait is neither refused nor answered before consent"
        );
        assert_eq!(h.app.pending_event_consents.len(), 1);

        let foreign = pane_watch(&mut h.app, &authority, watcher, sibling, Some(UNUSED_CONTEXT));
        assert!(
            matches!(foreign.try_recv(), Ok(HostSubscribeReply::Err { .. })),
            "a pane with no grant on another context's pane is refused"
        );
        assert_eq!(h.app.pending_event_consents.len(), 1, "no consent was raised for it");
    }

    #[test]
    fn socket_subscribe_refuses_a_scope_changed_after_admission() {
        assert_socket_subscribe_after_root_publish(true);
    }

    #[test]
    fn socket_subscribe_refuses_a_same_root_publish_after_admission() {
        assert_socket_subscribe_after_root_publish(false);
    }

    fn assert_socket_subscribe_after_root_publish(change_root: bool) {
        use crate::app::socket_caller::PaneIpcMessage;
        use crate::app::socket_policy::StreamFrame;
        use crate::broker::caller::PeerWitness;

        let mut h = HostHarness::new();
        let parent = h.add_focused_terminal();
        let child = h.add_focused_terminal();
        let authority = h.app.pane_authority(parent).unwrap();
        h.app.windows[0]
            .panes
            .get_mut(&child)
            .unwrap()
            .as_terminal_mut()
            .unwrap()
            .parent_owner = Some(authority.principal());

        let mut timeline = PluginTimeline::default();
        timeline
            .record_pane_lifecycle(h.app.windows[0].context_id, child, &PaneLifecycleEvent::Spawned)
            .unwrap();
        h.app.host_subscriptions = HostSubscriptionService::new(
            &crate::config::config_dir(),
            Arc::new(Mutex::new(timeline)),
        );
        let peer = PeerWitness::for_live_pids(&[h.shell_pid(parent)]);
        let admit = |app: &mut PlexiApp| {
            let (reply, rx) = mpsc::sync_channel(1);
            app.service_pane_ipc_message(PaneIpcMessage::Admit {
                peer: Some(peer.clone()),
                frame: StreamFrame::PaneLifecycleWait,
                scope: None,
                reply,
            });
            rx.try_recv().unwrap().unwrap().caller
        };
        let subscribe = |app: &mut PlexiApp, caller: crate::broker::caller::SocketCaller| {
            let (reply, rx) = mpsc::sync_channel(1);
            app.admit_subscribe_request(HostSubscribeRequest {
                publisher_plugin_id: PUBLISHER.into(),
                event_names: vec![STREAM.into()],
                payload_mode: PayloadMode::Full,
                trigger_mode: TriggerMode::Conversation,
                resource_id: Some(child.to_string()),
                from_pane_id: None,
                subscriber_override: Some("socket-watch-child".into()),
                principal: caller.principal().unwrap(),
                workspace_root_override: None,
                subscriber_authority: SubscriberAuthority::External,
                context_id_override: None,
                socket_caller: Some(caller),
                cancelled: None,
                reply,
            });
            rx.try_recv().expect("subscription answered inline")
        };

        let caller = admit(&mut h.app);
        let other_root = tempfile::tempdir().unwrap();
        let root = if change_root {
            other_root.path().to_path_buf()
        } else {
            h.workspace_root()
        };
        h.app.set_context_root(root, None);
        let HostSubscribeReply::Err { message } = subscribe(&mut h.app, caller) else {
            panic!("the pre-publish socket admission registered a subscription");
        };
        assert!(message.contains("scope changed"), "{message}");
        assert!(message.contains("republished"), "{message}");
        assert!(message.contains("send the request again"), "{message}");

        let fresh = admit(&mut h.app);
        assert!(matches!(
            subscribe(&mut h.app, fresh),
            HostSubscribeReply::Ok { .. }
        ));
    }
}

#[cfg(test)]
mod spawn_queue_age_tests {
    use super::spawn_file_age_secs;

    #[test]
    fn age_from_stamp() {
        assert_eq!(spawn_file_age_secs(Some(1_000), 91_000), Some(90));
        assert_eq!(spawn_file_age_secs(Some(5_000), 5_400), Some(0));
    }

    #[test]
    fn missing_or_future_stamp_is_none() {
        assert_eq!(spawn_file_age_secs(None, 91_000), None);
        assert_eq!(spawn_file_age_secs(Some(91_000), 1_000), None);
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
