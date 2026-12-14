use plexi_protocol::HostRequest;
use serde_json::json;

use super::socket_policy::{Refusal, StreamFrame};
use super::PlexiApp;
use crate::broker::caller::{PaneCaller, SocketCaller};
use crate::broker::gate::{
    AdmitRequest, PermissionMonitor, UseDecision, ASSISTANT_CROSS_CONTEXT_TOOL,
};
use crate::broker::principal::RecordOwner;
use crate::broker::{ActorScope, TargetType};

impl PlexiApp {
    /// The kernel witness matched the builtin Pi child to the same authority
    /// handle as its call credential. Pane verbs carry no token on the wire.
    pub(super) fn assistant_socket_pane<'a>(
        &self,
        caller: &'a SocketCaller,
    ) -> Option<&'a PaneCaller> {
        let pane = caller.pane()?;
        let view = self
            .windows
            .iter()
            .find_map(|window| window.panes.get(&pane.visible_pane))?;
        let binding = view.child_call_binding()?;
        std::sync::Arc::ptr_eq(binding.authority, &pane.authority).then_some(pane)
    }

    pub(super) fn admit_assistant_stream(
        &self,
        caller: &SocketCaller,
        frame: StreamFrame,
    ) -> Result<(), Refusal> {
        // Subscriptions already use the live caller scope and broker permits.
        if self.assistant_socket_pane(caller).is_some()
            && !matches!(frame, StreamFrame::EventsSubscribe | StreamFrame::CliTrace)
        {
            return Err(denied("This stream is unavailable to the Assistant."));
        }
        Ok(())
    }

    pub(super) fn admit_assistant_socket_request(
        &self,
        caller: &SocketCaller,
        request: &mut HostRequest,
    ) -> Result<(), Refusal> {
        let Some(pane) = self.assistant_socket_pane(caller) else {
            return Ok(());
        };
        log::info!(
            "assistant_socket: caller=pane:{} peer_pid={}",
            pane.visible_pane,
            pane.peer.pid
        );
        let admitted = pane.admitted_scope();
        let authority = admitted
            .current()
            .map_err(|error| denied(error.request_error()))?;
        let scope = authority.scope();
        if scope.context_id != pane.context_id {
            return Err(denied(
                "The Assistant's context changed. Retry the request.",
            ));
        }

        use HostRequest::*;
        let (target, target_context, action, read) = match request {
            ListPanes { context_id, .. } => (
                None,
                *context_id.get_or_insert(scope.context_id),
                "List panes",
                false,
            ),
            ListPluginTools { context_id, .. } => (
                None,
                context_id.unwrap_or(scope.context_id),
                "List app tools",
                false,
            ),
            GetPaneInfo { pane_id, .. }
            | GetPaneState { pane_id, .. }
            | CapturePane { pane_id, .. } => (
                Some(*pane_id),
                scope.context_id,
                "Read pane state and terminal output",
                true,
            ),
            // Root framebuffer crops cannot prove the source of the pixels.
            Screenshot { .. } => {
                return Err(denied(
                    "Scoped screenshots are unavailable to the Assistant.",
                ))
            }
            FocusPane { pane_id } => (Some(*pane_id), scope.context_id, "Focus pane", false),
            ClosePane { pane_id, .. } => (Some(*pane_id), scope.context_id, "Close pane", false),
            SendToPane { pane_id, .. } => {
                (Some(*pane_id), scope.context_id, "Send text to pane", false)
            }
            KeyPane { pane_id, .. }
            | ClickPane { pane_id, .. }
            | ClickPaneNode { pane_id, .. }
            | DragPane { pane_id, .. }
            | DropFile { pane_id, .. }
            | SendPaneAction { pane_id, .. } => (
                Some(*pane_id),
                scope.context_id,
                "Send input to pane",
                false,
            ),
            PaneStatus { pane_id, .. } => {
                (Some(*pane_id), scope.context_id, "Read pane status", false)
            }
            // Stint 2240: a bare terminal only. Running something in it goes
            // through `SendToPane`, which carries its own approval.
            SpawnPane {
                type_id,
                args,
                from_pane_id,
                path,
                workspace_root,
                target_context,
                context_name,
                agent,
                worktree,
                result_schema,
                ..
            } => {
                let extra = [
                    (type_id != "terminal", "an app or view"),
                    (!args.is_empty(), "a command"),
                    (agent.is_some(), "an agent"),
                    (worktree.is_some(), "a worktree"),
                    (path.is_some(), "an app path"),
                    (workspace_root.is_some(), "a workspace root"),
                    (target_context.is_some(), "a target context"),
                    (context_name.is_some(), "a context name"),
                    (result_schema.is_some(), "a result schema"),
                ]
                .into_iter()
                .find_map(|(set, what)| set.then_some(what));
                let from = *from_pane_id;
                let refuse = |why: String| {
                    log::info!(
                        "assistant_socket: spawn_pane pane={} from={from:?} refused: {why}",
                        pane.visible_pane
                    );
                    denied(why)
                };
                if let Some(what) = extra {
                    return Err(refuse(format!(
                        "The Assistant opens only a bare terminal pane; {what} is unavailable. \
                         To run something in the new pane, send it with `pane send`."
                    )));
                }
                // The split lands beside its anchor pane, else in the active
                // window (`admit_terminal_launch`); either may be another context.
                let destination = match from {
                    Some(anchor) => self
                        .windows
                        .iter()
                        .find(|window| window.panes.contains_key(&anchor))
                        .map(|window| window.context_id)
                        .ok_or_else(|| refuse(format!("Pane #{anchor} is unavailable.")))?,
                    None => self
                        .windows
                        .get(self.active_window)
                        .map(|window| window.context_id)
                        .ok_or_else(|| refuse("No window is open to place the pane in.".into()))?,
                };
                log::info!(
                    "assistant_socket: spawn_pane pane={} from={from:?} destination_context={destination} own_context={}",
                    pane.visible_pane,
                    scope.context_id
                );
                (from, destination, "Open terminal pane", false)
            }
            RunSecrets { cwd, workspace_root, .. } => {
                let target =
                    self.assistant_run_context(scope.context_id, cwd, workspace_root.as_deref())?;
                (None, target, "Request secrets for command", false)
            }

            // These handlers already resolve their authority from the live
            // pane. Plugin calls select only from that context's registry.
            GetBuildInfo { .. }
            | Wake
            | CallerContext { .. }
            | ListContexts { .. }
            | SetAgentState { .. }
            | NeedsYouApi { .. }
            | ListNeedsYou { .. }
            | CallPluginTool { .. }
            | AgentCall { .. }
            | AgentMessage { .. }
            | ListPermissions { .. }
            | ListPermissionRequests { .. }
            | ShowPermissionRequest { .. } => {
                return Ok(());
            }
            // Unscoped host inspection and control surfaces cannot be used
            // to bypass the scoped pane verbs above.
            _ => return Err(denied("This operation is unavailable to the Assistant.")),
        };
        let target_context = if let Some(target) = target {
            self.windows
                .iter()
                .find(|window| window.panes.contains_key(&target))
                .map(|window| window.context_id)
                .ok_or_else(|| denied(format!("Pane #{target} is unavailable.")))?
        } else {
            target_context
        };
        if target_context == scope.context_id {
            return Ok(());
        }
        if self.context_root_for(target_context).is_none() {
            return Err(denied("The target context is unavailable."));
        }

        let mut arguments = if read {
            // Pane inspection can return both state and scrollback under
            // the same disclosed read capability.
            json!({"type": "read_pane"})
        } else {
            serde_json::to_value(request).map_err(|error| denied(error.to_string()))?
        };
        if let Some(args) = arguments.as_object_mut() {
            args.remove("response_file");
            args.remove("operation_id");
            args.remove("generated_operation_id");
        }
        let resource = target.map_or_else(
            || format!("context:{target_context}"),
            |id| format!("context:{target_context}/pane:{id}"),
        );
        let place = target.map_or(
            crate::broker::ask::Target::Context(target_context),
            crate::broker::ask::Target::Pane,
        );
        let mut ask = crate::broker::ask::Ask::new(vec![if read {
            crate::broker::ask::Scope::Read { target: place }
        } else {
            let mut args = vec![match place {
                crate::broker::ask::Target::Pane(id) => ("pane".to_string(), id.to_string()),
                _ => ("context".to_string(), target_context.to_string()),
            }];
            if let Some(text) = arguments
                .get("text")
                .or_else(|| arguments.get("command"))
                .and_then(|value| value.as_str())
            {
                args.push(("text".to_string(), text.to_string()));
            }
            crate::broker::ask::Scope::Use {
                tool: action.to_string(),
                args,
            }
        }]);
        ask.facts.push(crate::broker::ask::Fact::InContext {
            id: target_context,
            name: self.context_name_for(target_context),
        });
        let arguments = json!({
            "resource": resource,
            "pane": target,
            "origin_revision": scope.revision,
            "target_revision": self.context_scope_revision(target_context),
            "arguments": arguments,
        })
        .to_string();
        let monitor = PermissionMonitor::loaded(&authority.grant().profile)
            .ok_or_else(|| denied("The Assistant's permission broker is unavailable."))?;
        let principal = pane.principal();
        let posture = authority
            .grant()
            .posture()
            .map_err(|error| denied(error.to_string()))?;
        let workspace_root = crate::platform::path::canonical_or_self(&scope.workspace_root);
        let call_id = format!("assistant-context-{}", uuid::Uuid::new_v4());
        let request = AdmitRequest {
            call_id: &call_id,
            tool: ASSISTANT_CROSS_CONTEXT_TOOL,
            input_json: &arguments,
            principal: &principal,
            actor_scope: ActorScope::User,
            trust_origin: "assistant_socket",
            workspace_root: &workspace_root,
            context_id: scope.context_id,
            package_id: "assistant",
            instance_id: pane.visible_pane,
            target_type: TargetType::HostTool,
        };
        match monitor.admit_asked_use(request, posture, &ask) {
            UseDecision::Required { pending_request_id } => Err(Refusal {
                code: "approval_required",
                message: format!("Approve the cross-context request in Plexi, then retry ({pending_request_id})."),
            }),
            UseDecision::Denied => Err(denied("Cross-context access was denied.")),
            UseDecision::Allowed { approved, grant_id, fingerprint, resource_id } => {
                monitor.note_use(&RecordOwner::requester(&principal), &call_id, &grant_id,
                    &fingerprint, &resource_id, "").map_err(denied)?;
                let _permitted = monitor.commit(&approved).map_err(denied)?;
                log::info!("assistant_socket: cross-context access allowed source={} target={resource_id} grant={grant_id}", pane.visible_pane);
                Ok(())
            }
        }
    }

    fn assistant_run_context(
        &self,
        origin: u64,
        cwd: &std::path::Path,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<u64, Refusal> {
        use crate::platform::path::canonical_or_self;

        let cwd = canonical_or_self(cwd);
        let root = workspace_root.map(canonical_or_self);
        let workspace = root.as_deref().unwrap_or(&cwd);
        if !cwd.starts_with(workspace) {
            return Err(denied(
                "The command's working directory must be inside its workspace.",
            ));
        }
        if self.context_authority_root(origin).as_deref() == Some(workspace) {
            return Ok(origin);
        }
        self.router
            .iter()
            .find(|context| Self::authority_root_for(&context.root) == workspace)
            .map(|context| context.context_id)
            .ok_or_else(|| denied("The command's context is unavailable."))
    }

    pub(super) fn assistant_pointer_is_within_pane(
        &self,
        pane_id: u64,
        (window_index, tile): (usize, egui_tiles::TileId),
        positions: &[egui::Pos2],
    ) -> bool {
        let window = &self.windows[window_index];
        let builtin = window
            .panes
            .get(&pane_id)
            .and_then(crate::host::pane::Pane::as_view)
            .is_some_and(|pane| matches!(pane.runtime, crate::host::pane::ViewRuntime::Builtin(_)));
        if !builtin {
            // Canvas apps receive a pane-addressed event in their render path.
            return true;
        }

        // Builtins use egui's window-wide pointer input. Bound it to the
        // target's clipped presentation before queuing any absolute position.
        window_index == self.active_window
            && window.zoomed_pane.is_none_or(|zoomed| zoomed == tile)
            && self.overlay_surface().is_none()
            && self
                .published_strips
                .layout(window.context_id)
                .and_then(|layout| layout.pane(pane_id))
                .filter(|pane| pane.is_visible)
                .is_some_and(|pane| {
                    let rect = pane.hit_rect;
                    positions.iter().all(|&pos| {
                        rect.contains(pos) && pos.x < rect.max.x && pos.y < rect.max.y
                    })
                })
    }
}

fn denied(message: impl Into<String>) -> Refusal {
    Refusal {
        code: "permission_denied",
        message: message.into(),
    }
}
