//! Lifecycle methods — per-frame drain and tick operations on PlexiApp.

use crate::app::PlexiApp;
use crate::rpc::write_json_response;

mod admission;
mod agents;
mod contexts;
mod input;
mod observe;
mod panes;
mod routines;
mod services;
mod slots;
mod spawn_queue;
mod status;
mod subscriptions;
mod terminal;

impl PlexiApp {
    pub(in crate::app) fn drain_pane_cmd_channel(&mut self) {
        while let Ok(message) = self.pane_ipc_rx.try_recv() {
            self.service_pane_ipc_message(message);
        }
        self.drain_launch_preparations();
        self.drain_pending_user_commands();
        self.drain_user_command_runs();
        self.drain_event_subscribe_channel();
    }

    /// The admission entry for one queued message (stint 1285): classify a
    /// socket peer once, apply the request's policy, and dispatch with the
    /// typed origin. A refused request never reaches a handler.
    pub(crate) fn service_pane_ipc_message(
        &mut self,
        message: crate::app::socket_caller::PaneIpcMessage,
    ) {
        use crate::app::socket_caller::{Ingress, PaneIpcMessage};
        use crate::app::socket_policy;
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
                    Ok(crate::app::socket_caller::StreamAdmission {
                        caller: caller.clone(),
                        dashboard,
                    })
                });
                if let Err(refusal) = &admitted {
                    socket_policy::trace_refusal(
                        frame.as_str(),
                        &caller,
                        Some(frame.policy()),
                        refusal,
                    );
                }
                if reply.send(admitted).is_err() {
                    log::debug!(
                        "socket_policy: {} connection left before admission",
                        frame.as_str()
                    );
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
            plexi_protocol::HostRequest::SubmitAssistantTurn { .. }
            | plexi_protocol::HostRequest::StopSpeaking { .. }
            | plexi_protocol::HostRequest::AgentsDashboard { .. }
            | plexi_protocol::HostRequest::AssistantHostTool { .. }
            | plexi_protocol::HostRequest::ResourceLease { .. }
            | plexi_protocol::HostRequest::ListPermissionRequests { .. }
            | plexi_protocol::HostRequest::ShowPermissionRequest { .. }
            | plexi_protocol::HostRequest::ResolvePermissionRequest { .. }
            | plexi_protocol::HostRequest::Permissions { .. }
            | plexi_protocol::HostRequest::Experiments { .. }
            | plexi_protocol::HostRequest::CallerContext { .. }
            | plexi_protocol::HostRequest::FileOpen { .. }
            | plexi_protocol::HostRequest::ConfigOpen { .. }
            | plexi_protocol::HostRequest::ListNeedsYou { .. }
            | plexi_protocol::HostRequest::ResolveNeedsYou { .. }
            | plexi_protocol::HostRequest::NeedsYouApi { .. }
            | plexi_protocol::HostRequest::PaneSecretList { .. }
            | plexi_protocol::HostRequest::SecretList { .. }
            | plexi_protocol::HostRequest::OpenrouterSecretStatus { .. }
            | plexi_protocol::HostRequest::SecretGet { .. }
            | plexi_protocol::HostRequest::SecretSet { .. }
            | plexi_protocol::HostRequest::SecretDelete { .. }
            | plexi_protocol::HostRequest::RunSecrets { .. }
            | plexi_protocol::HostRequest::AgentsApi { .. }
            | plexi_protocol::HostRequest::LogMarker { .. }
            | plexi_protocol::HostRequest::GetBuildInfo { .. }
            | plexi_protocol::HostRequest::ListPermissions { .. } => {
                self.handle_service_request(origin, &cmd)
            }
            plexi_protocol::HostRequest::SetPaneTitle { .. }
            | plexi_protocol::HostRequest::ListPanes { .. }
            | plexi_protocol::HostRequest::ListContexts { .. }
            | plexi_protocol::HostRequest::GetPaneInfo { .. }
            | plexi_protocol::HostRequest::GetPreviousPaneInfo { .. }
            | plexi_protocol::HostRequest::PaneZoom { .. }
            | plexi_protocol::HostRequest::PaneSwap { .. }
            | plexi_protocol::HostRequest::WorkspaceSnapshot { .. }
            | plexi_protocol::HostRequest::ShowHost { .. }
            | plexi_protocol::HostRequest::ReloadConfig { .. }
            | plexi_protocol::HostRequest::FocusHistory { .. }
            | plexi_protocol::HostRequest::FocusPane { .. }
            | plexi_protocol::HostRequest::ClosePane { .. }
            | plexi_protocol::HostRequest::SpawnPane { .. } => {
                self.handle_pane_request(origin, &cmd)
            }
            plexi_protocol::HostRequest::SlotWrite { .. }
            | plexi_protocol::HostRequest::SlotWait { .. }
            | plexi_protocol::HostRequest::PaneMessageSend { .. }
            | plexi_protocol::HostRequest::PaneMessageRecv { .. }
            | plexi_protocol::HostRequest::PaneResultSchemaSet { .. }
            | plexi_protocol::HostRequest::PaneResultWrite { .. }
            | plexi_protocol::HostRequest::PaneResultRead { .. }
            | plexi_protocol::HostRequest::SlotRead { .. }
            | plexi_protocol::HostRequest::SlotList { .. }
            | plexi_protocol::HostRequest::SlotDelete { .. }
            | plexi_protocol::HostRequest::WorkspaceCleanSlots { .. } => {
                self.handle_slot_request(origin, &cmd)
            }
            plexi_protocol::HostRequest::SendToPane { .. }
            | plexi_protocol::HostRequest::PaneHeartbeat { .. }
            | plexi_protocol::HostRequest::KeyPane { .. }
            | plexi_protocol::HostRequest::DropFile { .. }
            | plexi_protocol::HostRequest::ClickPane { .. }
            | plexi_protocol::HostRequest::ClickPaneNode { .. }
            | plexi_protocol::HostRequest::DragPane { .. } => {
                self.handle_input_request(origin, &cmd)
            }
            plexi_protocol::HostRequest::CapturePane { .. }
            | plexi_protocol::HostRequest::PaneStatus { .. }
            | plexi_protocol::HostRequest::Screenshot { .. }
            | plexi_protocol::HostRequest::HostKey { .. }
            | plexi_protocol::HostRequest::GetPaneState { .. }
            | plexi_protocol::HostRequest::SendPaneAction { .. }
            | plexi_protocol::HostRequest::CallPluginTool { .. }
            | plexi_protocol::HostRequest::ListPluginTools { .. } => {
                self.handle_observe_request(origin, &cmd)
            }
            plexi_protocol::HostRequest::SetAgentState { .. }
            | plexi_protocol::HostRequest::SetPipStatus { .. }
            | plexi_protocol::HostRequest::GetAgentStates { .. }
            | plexi_protocol::HostRequest::Notify { .. }
            | plexi_protocol::HostRequest::DismissNotification { .. } => {
                self.handle_status_request(origin, &cmd)
            }
            plexi_protocol::HostRequest::ContextRename { .. }
            | plexi_protocol::HostRequest::ContextClose { .. }
            | plexi_protocol::HostRequest::ContextPark { .. }
            | plexi_protocol::HostRequest::CreateContext { .. }
            | plexi_protocol::HostRequest::CreateSubContext { .. }
            | plexi_protocol::HostRequest::FocusContext { .. }
            | plexi_protocol::HostRequest::SetContextRoot { .. }
            | plexi_protocol::HostRequest::SetContextDescription { .. }
            | plexi_protocol::HostRequest::ZoomIntoContext { .. }
            | plexi_protocol::HostRequest::ZoomOutOfContext
            | plexi_protocol::HostRequest::PushPaneToSubcontext { .. }
            | plexi_protocol::HostRequest::MovePaneIntoContext { .. } => {
                self.handle_context_request(origin, &cmd)
            }
            plexi_protocol::HostRequest::AgentCall { .. }
            | plexi_protocol::HostRequest::AgentMessage { .. }
            | plexi_protocol::HostRequest::AgentSpawn { .. }
            | plexi_protocol::HostRequest::AgentWait { .. }
            | plexi_protocol::HostRequest::AgentDone { .. }
            | plexi_protocol::HostRequest::AgentNext { .. }
            | plexi_protocol::HostRequest::AgentFleet { .. }
            | plexi_protocol::HostRequest::AgentFleetDismiss { .. }
            | plexi_protocol::HostRequest::AgentAsk { .. }
            | plexi_protocol::HostRequest::AgentOpen { .. }
            | plexi_protocol::HostRequest::AgentNewChat { .. }
            | plexi_protocol::HostRequest::AgentReopen { .. } => {
                self.handle_agent_request(origin, &cmd)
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
                        log::info!("pane_ipc: shutdown refused while another quit is in progress");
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
}
