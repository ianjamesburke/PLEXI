//! Event subscription admission and its channel drain.

use crate::app::PlexiApp;

impl PlexiApp {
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
        // returns a parked consent for the attention queue.
        if let Some(consent) = self.host_subscriptions.classify_subscribe_request(req) {
            self.pending_event_consents.push_back(consent);
        }
    }

    pub(super) fn drain_event_subscribe_channel(&mut self) {
        self.pending_event_consents
            .retain(|consent| !consent.is_cancelled() && !consent.reject_stale());
        if !self.pending_event_consents.is_empty() {
            // A publish socket can close without another host message.
            self.ctx
                .request_repaint_after(std::time::Duration::from_millis(500));
        }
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
                self.ctx.request_repaint();
            }
        }
    }
}

#[cfg(test)]
mod subscription_tests {
    use super::*;
    use crate::broker::{principal::Principal, ActorType};
    use crate::host::event_subscriptions::{
        HostSubscribeReply, HostSubscribeRequest, HostSubscriptionService, SubscriberAuthority,
    };
    use crate::host::pane_lifecycle::PaneLifecycleEvent;
    use crate::host::pane_lifecycle::{PUBLISHER, STREAM};
    use crate::host::plugin_timeline::{AdmittedScope, PluginTimeline};
    use crate::testing::HostHarness;
    use plexi_protocol::{PayloadMode, TriggerMode};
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

        let foreign = pane_watch(
            &mut h.app,
            &authority,
            watcher,
            sibling,
            Some(UNUSED_CONTEXT),
        );
        assert!(
            matches!(foreign.try_recv(), Ok(HostSubscribeReply::Err { .. })),
            "a pane with no grant on another context's pane is refused"
        );
        assert_eq!(
            h.app.pending_event_consents.len(),
            1,
            "no consent was raised for it"
        );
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
            .record_pane_lifecycle(
                h.app.windows[0].context_id,
                child,
                &PaneLifecycleEvent::Spawned,
            )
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
