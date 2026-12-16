//! Host-owned event subscription + publish core.
//!
//! One permission model, one delivery lifecycle, one schema. Both
//! agent-facing transports — the CLI NDJSON stream (`plexi events
//! subscribe`/`emit`/`declare`) and the host-level MCP server — wrap this
//! module. They are transports only, never second event buses.
//!
//! CLI/agent *publish* (declare + emit) is gated symmetrically to subscribe:
//! a foreign identity is broker-checked on `TargetType::PluginEventStream` the
//! first time and, on `AllowAlways`, its grant persists — see
//! [`HostSubscriptionService::classify_publish_request`]. Read and write use
//! distinct grant targets (publish targets carry a `publish:` prefix), so an
//! Allow-Always granted on a read prompt never authorizes an emit, nor the
//! reverse.
//!
//! - [`HostSubscriptionService`] is the single broker-gated path that turns a
//!   subscribe request into a [`SubscriptionRecord`]. Python and Rust WASM plugin
//!   runtimes use it alongside CLI and host MCP transports.
//! - The service owns the host grant store, posture, and global timeline. Every
//!   caller supplies a host-stamped delivery identity; plugin runtimes also supply
//!   their host-known plugin identity and workspace for authorization.

use std::path::{Path, PathBuf};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};

use crate::broker::principal::Principal;
use crate::broker::{
    ActorScope, ActorType, Decision, GrantDuration, GrantRecord, GrantSource, PermissionPosture,
    PermissionRequest, ResourceScope,
};
use crate::host::event_log;
use crate::host::plugin_timeline::{EmittedEvent, PluginTimeline, SubscriptionRecord};
use plexi_protocol::{EventStreamDecl, PayloadMode, TriggerMode};

pub fn plugin_subscriber_id(pane_id: u64) -> String {
    format!("app-pane:{pane_id}")
}

/// Evaluate broker grants for a subscription and, on a unanimous `Allow`,
/// record it in `timeline`. One `TargetType::PluginEventStream` evaluation per
/// event name (`"<plugin_id>::<event>"`, or `"<plugin_id>::*"` for all streams);
/// the strictest non-allow decision short-circuits and nothing is recorded.
///
/// Retained as a focused policy test seam. Production callers use
/// [`HostSubscriptionService::classify_subscribe_request`] so `Ask` decisions
/// can enter the shared consent UI.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub fn evaluate_and_record_subscription(
    grant_store: &crate::broker::GrantStore,
    posture: Option<&PermissionPosture>,
    workspace_root: Option<&Path>,
    timeline: &Arc<Mutex<PluginTimeline>>,
    publisher_plugin_id: &str,
    subscriber_type: ActorType,
    subscriber_id: &str,
    subscriber_context_id: u64,
    event_names: Vec<String>,
    payload_mode: PayloadMode,
    trigger_mode: TriggerMode,
    resource_id: Option<String>,
    duration: GrantDuration,
) -> Result<String, Decision> {
    let decision = evaluate_subscription(
        grant_store,
        posture,
        workspace_root,
        publisher_plugin_id,
        &Principal::from_actor(subscriber_type, subscriber_id, None)
            .expect("test subscriber is a requesting principal"),
        ActorScope::User,
        None,
        &event_names,
    );
    if decision != Decision::Allow {
        log::info!(
            "event_subscriptions: subscription to '{publisher_plugin_id}' events for \
             {subscriber_type:?} '{subscriber_id}' blocked by broker ({})",
            decision.as_str()
        );
        return Err(decision);
    }
    let permit = crate::broker::permit::delivery_fixture(
        subscriber_type,
        subscriber_id,
        publisher_plugin_id,
        &event_names,
    );
    Ok(record_subscription(
        timeline,
        publisher_plugin_id,
        subscriber_type,
        subscriber_id,
        subscriber_context_id,
        event_names,
        payload_mode,
        trigger_mode,
        resource_id,
        duration,
        permit,
    ))
}

/// The broker target ids a subscription (read) touches: one `"<plugin>::<event>"`
/// per concrete member. An all-streams request is expanded to its members
/// before it gets here, so no synthetic `"<plugin>::*"` target is ever
/// decided for a read (stint 1632).
///
/// Read and write grants must never satisfy each other: an Allow-Always the user
/// granted on a read prompt must not silently authorize an emit, and vice versa.
/// Subscribe targets are the bare `"<plugin>::<event>"` form; publish targets carry
/// a `publish:` prefix ([`publish_targets`]) so a grant matches only the
/// operation it was granted for.
fn subscription_targets(publisher_plugin_id: &str, event_names: &[String]) -> Vec<String> {
    event_names
        .iter()
        .map(|n| format!("{publisher_plugin_id}::{n}"))
        .collect()
}

/// The broker target ids a publish (declare/emit) touches — the subscribe
/// targets with a `publish:` prefix so publish grants and subscribe grants are
/// distinct and can never match each other (see [`subscription_targets`]).
fn publish_targets(plugin_id: &str, event_names: &[String]) -> Vec<String> {
    if event_names.is_empty() {
        return vec![format!("publish:{plugin_id}::*")];
    }
    subscription_targets(plugin_id, event_names)
        .into_iter()
        .map(|t| format!("publish:{t}"))
        .collect()
}

fn event_stream_request(
    principal: &Principal,
    actor_scope: ActorScope,
    target: &str,
    workspace: &Path,
    session_id: Option<&str>,
    resource_id: Option<&str>,
) -> PermissionRequest {
    use crate::host::pane_lifecycle::{PUBLISHER, STREAM};
    let mut binding = crate::broker::ExactBinding::event_stream(
        principal,
        actor_scope,
        target,
        workspace,
        session_id.map(str::to_string),
    );
    if let Some(pane_id) =
        resource_id.filter(|_| target.split_once("::") == Some((PUBLISHER, STREAM)))
    {
        binding.resource_scope = ResourceScope::Pane;
        binding.resource_id = Some(pane_id.to_owned());
    }
    PermissionRequest::exact(&binding)
}

/// Run the broker over every target a subscription touches and return the
/// strictest decision (`Deny` > `Ask` > `Allow`) for subscription test fixtures.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn evaluate_subscription(
    grant_store: &crate::broker::GrantStore,
    posture: Option<&PermissionPosture>,
    workspace_root: Option<&Path>,
    publisher_plugin_id: &str,
    subscriber: &Principal,
    actor_scope: ActorScope,
    session_id: Option<&str>,
    event_names: &[String],
) -> Decision {
    evaluate_targets(
        grant_store,
        posture,
        workspace_root,
        subscriber,
        actor_scope,
        session_id,
        "event.subscribe",
        &subscription_targets(publisher_plugin_id, event_names),
        None,
    )
}

/// Admit a subscription to exactly `event_names` in the profile's live
/// store, claiming any once grant a member rests on for this registration.
/// `allowed_once` means a person just allowed this one registration: a once
/// grant is created, already claimed, only for members nothing else allows.
/// The coverage pairs each admitted member with its approved question; the
/// delivery permit asks it again at every commit (stint 1716).
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit_stream_members(
    monitor: &Arc<crate::broker::gate::PermissionMonitor>,
    posture: Option<&PermissionPosture>,
    workspace_root: Option<&Path>,
    publisher_plugin_id: &str,
    subscriber: &Principal,
    actor_scope: ActorScope,
    session_id: Option<&str>,
    event_names: &[String],
    allowed_once: bool,
) -> Result<crate::broker::permit::Coverage, Decision> {
    admit_stream_members_for_resource(
        monitor,
        posture,
        workspace_root,
        publisher_plugin_id,
        subscriber,
        actor_scope,
        session_id,
        event_names,
        None,
        allowed_once,
    )
}

#[allow(clippy::too_many_arguments)]
fn admit_stream_members_for_resource(
    monitor: &Arc<crate::broker::gate::PermissionMonitor>,
    posture: Option<&PermissionPosture>,
    workspace_root: Option<&Path>,
    publisher_plugin_id: &str,
    subscriber: &Principal,
    actor_scope: ActorScope,
    session_id: Option<&str>,
    event_names: &[String],
    resource_id: Option<&str>,
    allowed_once: bool,
) -> Result<crate::broker::permit::Coverage, Decision> {
    let approved = admit_targets(
        monitor,
        posture,
        workspace_root,
        subscriber,
        actor_scope,
        session_id,
        "event.subscribe",
        &subscription_targets(publisher_plugin_id, event_names),
        resource_id,
        allowed_once,
    )?;
    let members = event_names.iter().cloned().zip(approved).collect();
    Ok(crate::broker::permit::Coverage::new(
        Arc::clone(monitor),
        members,
    ))
}

/// Admit `principal` to every event-stream target of one operation in the
/// profile's live store, claiming any once grant a target rests on.
/// `allowed_once` means a person just allowed this one use: a once grant is
/// created, already claimed, only for targets nothing else allows.
#[allow(clippy::too_many_arguments)]
fn admit_targets(
    monitor: &Arc<crate::broker::gate::PermissionMonitor>,
    posture: Option<&PermissionPosture>,
    workspace_root: Option<&Path>,
    principal: &Principal,
    actor_scope: ActorScope,
    session_id: Option<&str>,
    operation: &str,
    targets: &[String],
    resource_id: Option<&str>,
    allowed_once: bool,
) -> Result<Vec<crate::broker::gate::Approved>, Decision> {
    let trace = |target: &str, decision: Decision, mechanism: &str| {
        crate::broker::principal::AdmissionTrace {
            principal,
            effect: &format!("{operation}:{target}"),
            resource_class: "app_event_stream",
            decision: decision.as_str(),
            mechanism,
            call_id: "",
            outcome_ref: "",
        }
        .emit();
    };
    let Some(workspace) = workspace_root else {
        for target in targets {
            trace(target, Decision::Deny, "missing_workspace");
        }
        return Err(Decision::Deny);
    };
    let questions = targets
        .iter()
        .map(|target| {
            event_stream_request(
                principal,
                actor_scope,
                target,
                workspace,
                session_id,
                resource_id,
            )
        })
        .collect();
    let once_row = |request: &PermissionRequest| {
        let mut row = GrantRecord::event_stream_allow(
            principal,
            request.actor_scope,
            &request.target_id,
            workspace,
            GrantDuration::Once,
            GrantSource::Session,
            request.session_id.clone(),
        );
        row.resource_scope = request.resource_scope;
        row.resource_id.clone_from(&request.resource_id);
        row
    };
    let admitted = if allowed_once {
        monitor.admit_questions_allowed_once(questions, posture, &once_row)
    } else {
        monitor.admit_questions(questions, posture)
    };
    let decision = admitted.as_ref().err().copied().unwrap_or(Decision::Allow);
    for target in targets {
        trace(target, decision, "broker_admission");
    }
    Ok(admitted?
        .into_iter()
        .map(|(approved, _)| approved)
        .collect())
}

/// Ask the live monitor, read-only, for the strictest current decision
/// (`Deny` > `Ask` > `Allow`) over `targets`. Files no ask, claims no once.
#[allow(clippy::too_many_arguments)]
fn inspect_targets(
    monitor: &crate::broker::gate::PermissionMonitor,
    posture: Option<&PermissionPosture>,
    workspace: &Path,
    principal: &Principal,
    actor_scope: ActorScope,
    targets: &[String],
    resource_id: Option<&str>,
) -> Decision {
    targets
        .iter()
        .map(|target| {
            let request =
                event_stream_request(principal, actor_scope, target, workspace, None, resource_id);
            monitor.inspect(request, posture).decision
        })
        .fold(Decision::Allow, |worst, next| match (worst, next) {
            (Decision::Deny, _) | (_, Decision::Deny) => Decision::Deny,
            (Decision::Ask, _) | (_, Decision::Ask) => Decision::Ask,
            _ => Decision::Allow,
        })
}

/// Run the grant store over an explicit target-id list and return the
/// strictest decision (`Deny` > `Ask` > `Allow`). Historical test fixture
/// only: production admits through the monitor ([`admit_targets`]).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn evaluate_targets(
    grant_store: &crate::broker::GrantStore,
    posture: Option<&PermissionPosture>,
    workspace_root: Option<&Path>,
    principal: &Principal,
    actor_scope: ActorScope,
    session_id: Option<&str>,
    operation: &str,
    targets: &[String],
    resource_id: Option<&str>,
) -> Decision {
    let trace = |target: &str, decision: Decision, mechanism: &str| {
        crate::broker::principal::AdmissionTrace {
            principal,
            effect: &format!("{operation}:{target}"),
            resource_class: "app_event_stream",
            decision: decision.as_str(),
            mechanism,
            call_id: "",
            outcome_ref: "",
        }
        .emit();
    };
    let Some(workspace) = workspace_root else {
        for target in targets {
            trace(target, Decision::Deny, "missing_workspace");
        }
        return Decision::Deny;
    };
    let mechanism = if posture.is_some() {
        "grant_store+posture"
    } else {
        "grant_store"
    };
    let mut strictest = Decision::Allow;
    for target in targets {
        let req = event_stream_request(
            principal,
            actor_scope,
            target,
            workspace,
            session_id,
            resource_id,
        );
        let decision = grant_store.evaluate(&req, posture);
        trace(target, decision, mechanism);
        match decision {
            Decision::Allow => {}
            Decision::Deny => strictest = Decision::Deny,
            Decision::Ask => {
                if strictest != Decision::Deny {
                    strictest = Decision::Ask;
                }
            }
        }
    }
    strictest
}

/// Add a subscription to `timeline` and return its id. Performs no broker
/// check: the caller has already established consent (a unanimous `Allow`
/// grant or an interactive user approval) and holds the broker's delivery
/// permit for this subscriber and publisher.
#[allow(clippy::too_many_arguments)]
pub fn record_subscription(
    timeline: &Arc<Mutex<PluginTimeline>>,
    publisher_plugin_id: &str,
    subscriber_type: ActorType,
    subscriber_id: &str,
    subscriber_context_id: u64,
    event_names: Vec<String>,
    payload_mode: PayloadMode,
    trigger_mode: TriggerMode,
    resource_id: Option<String>,
    duration: GrantDuration,
    permit: crate::host::plugin_timeline::DeliveryPermit,
) -> String {
    let subscription_id = format!("sub-{}", uuid::Uuid::new_v4());
    log::info!(
        "event_subscriptions: recorded subscription {subscription_id} for {subscriber_type:?} \
         '{subscriber_id}' (context={subscriber_context_id}) -> '{publisher_plugin_id}' \
         {event_names:?} (payload={payload_mode:?}, trigger={trigger_mode:?}) {permit:?}"
    );
    timeline
        .lock()
        .unwrap()
        .add_subscription(SubscriptionRecord {
            subscription_id: subscription_id.clone(),
            subscriber_type,
            subscriber_id: subscriber_id.to_string(),
            plugin_id: publisher_plugin_id.to_string(),
            event_names,
            payload_mode,
            trigger_mode,
            resource_id,
            duration,
            subscriber_context_id,
            created_at: event_log::now_timestamp(),
            permit,
        });
    subscription_id
}

/// Mint the delivery permit for an admitted subscriber over the broker's
/// coverage. A pane subscriber must still be at the incarnation and revision
/// it was admitted under.
fn mint_delivery_permit(
    authority: &SubscriberAuthority,
    subscriber_type: ActorType,
    subscriber_id: &str,
    publisher_plugin_id: &str,
    coverage: crate::broker::permit::Coverage,
) -> Result<crate::host::plugin_timeline::DeliveryPermit, String> {
    use crate::broker::permit::{mint_pane, mint_unbound, DeliverEvents};
    let target = DeliverEvents::target(subscriber_type, subscriber_id, publisher_plugin_id);
    match authority {
        SubscriberAuthority::Pane(admitted) => {
            mint_pane(admitted.clone(), target, coverage).map_err(Into::into)
        }
        SubscriberAuthority::Plugin => Ok(mint_unbound("plugin", target, coverage)),
        SubscriberAuthority::Run => Ok(mint_unbound("run", target, coverage)),
        SubscriberAuthority::External => Ok(mint_unbound("external", target, coverage)),
        SubscriberAuthority::Sealed => {
            Err("a sealed pane authority holds no delivery permit".into())
        }
    }
}

/// An in-memory subscribe request handed from a transport's connection thread
/// to the host UI thread. The UI thread owns the [`HostSubscriptionService`]
/// (grant store + pane→identity trust), so identity resolution and the broker
/// check happen there; the connection thread then waits on timeline publication
/// and streams its queued deliveries. Not serialized — `reply` is a live
/// channel.
pub struct HostSubscribeRequest {
    pub publisher_plugin_id: String,
    /// Empty = subscribe to all of the plugin's declared streams.
    pub event_names: Vec<String>,
    pub payload_mode: PayloadMode,
    pub trigger_mode: TriggerMode,
    pub resource_id: Option<String>,
    /// Pane id stamped by the host PTY env (`PLEXI_PANE_ID`), forwarded by the
    /// transport. Host-trusted: the CLI cannot pass a subscriber identity flag.
    pub from_pane_id: Option<u64>,
    /// Transport-supplied subscriber id — the *delivery routing key*: where this
    /// specific in-flight wait's events are queued and torn down. Must be unique
    /// per concurrent waiter (e.g. the host MCP server mints `mcp:host:<uuid>`),
    /// never sourced from an untrusted client argument.
    pub subscriber_override: Option<String>,
    /// The requester established by the host transport before enqueueing.
    pub principal: Principal,
    /// Workspace used for broker posture evaluation, resolved by the caller
    /// from the subscriber's host-established `ScopeOrigin` (stint 0724
    /// Phase D — there is no ambient service-level fallback). `None` only
    /// when the caller has no resolvable pane (e.g. an outside-pane CLI
    /// connection), in which case the broker check runs with no workspace
    /// context.
    pub workspace_root_override: Option<PathBuf>,
    /// Who the subscriber is, resolved by the transport (stint 1632). A pane
    /// subscriber is evaluated under the meet of its grant's ceiling and the
    /// host posture, so a pane's explicit deny is never weakened to a prompt
    /// or a grant; there is no pane variant without its grant.
    pub subscriber_authority: SubscriberAuthority,
    /// The subscriber's host-established context id, resolved the same way
    /// as `workspace_root_override` — the viewer side of `evaluate_reach`
    /// for every stream this subscription will ever match against. `None`
    /// only when the caller has no resolvable pane; resolved to `0` (matches
    /// no real context, mirroring `AgentHost`'s pre-attach sentinel) at the
    /// point the request is classified.
    pub context_id_override: Option<u64>,
    /// The command-socket caller the admission entry classified (stint
    /// 1285). `Some` only for the raw CLI-socket transport, whose
    /// `from_pane_id` is then always `None`: no wire field names a pane.
    /// `None` for transports that establish identity another way (host
    /// MCP's bearer credential, a plugin's own host-known pane id).
    pub socket_caller: Option<crate::broker::caller::SocketCaller>,
    pub cancelled: Option<Box<dyn Fn() -> bool + Send>>,
    pub reply: SyncSender<HostSubscribeReply>,
}

/// The resolved principal behind a subscribe request.
#[derive(Clone, Debug)]
pub enum SubscriberAuthority {
    /// A pane incarnation, at the scope revision the request was admitted
    /// under. The revision must still hold when consent is given and at
    /// every delivery.
    Pane(crate::host::plugin_timeline::AdmittedScope),
    /// A plugin view instance: bounded by its capabilities, not a pane grant.
    Plugin,
    /// A team run principal whose token acts for no pane.
    Run,
    /// A caller the host identified as no pane of its own.
    External,
    /// A pane caller whose authority could not be established: refused.
    Sealed,
}

impl SubscriberAuthority {
    /// The pane grant's ceiling, or a refusal for a sealed or revoked one.
    fn ceiling(&self) -> Result<Option<PermissionPosture>, String> {
        match self {
            Self::Pane(admitted) => admitted
                .current()?
                .grant()
                .posture()
                .map(|p| p.cloned())
                .map_err(|sealed| sealed.to_string()),
            Self::Plugin | Self::Run | Self::External => Ok(None),
            Self::Sealed => Err(crate::broker::pane_authority::SealedAuthority {
                reason: crate::broker::pane_authority::SealReason::Unestablished,
            }
            .to_string()),
        }
    }

    fn admitted(&self) -> Option<crate::host::plugin_timeline::AdmittedScope> {
        match self {
            Self::Pane(admitted) => Some(admitted.clone()),
            Self::Plugin | Self::Run | Self::External | Self::Sealed => None,
        }
    }
}

/// A subscribe or publish request the broker answered with `Ask`: it needs an
/// explicit user decision before the effect is applied. The UI thread parks one
/// of these (holding the transport's live `reply` channel inside `action`) and
/// queues a decision in attention; [`HostSubscriptionService::resolve_consent`]
/// answers it.
///
/// Identity is already host-stamped here — the queue shows it, it is never
/// taken from the user's click.
pub struct PendingEventConsent {
    pub subscriber_type: ActorType,
    /// Delivery routing key — unique per waiter; the recorded subscription and
    /// its teardown key on this.
    pub subscriber_id: String,
    /// Authorization identity — stable actor the broker grant is persisted
    /// against on `AllowAlways` (#2290). Equals `subscriber_id` unless the
    /// transport decoupled them (host MCP: `mcp:host`).
    pub principal: Principal,
    /// App-id namespace the streams live under.
    pub plugin_id: String,
    /// Concrete stream names touched; an all-streams request was expanded to
    /// its declared members at admission. Drives both the consent label and
    /// the `AllowAlways` grant targets.
    pub event_names: Vec<String>,
    /// The pane scope the request was admitted under: consent given after a
    /// scope change cannot release the effect.
    pub admitted: Option<crate::host::plugin_timeline::AdmittedScope>,
    /// The subscriber/publisher's host-established context id, resolved once
    /// at classify time and carried in the parked struct — never re-resolved
    /// when the user later answers the request (command-handler data must be
    /// self-contained; by the time `resolve_consent` runs, the pane that
    /// requested this may have closed).
    pub subscriber_context_id: u64,
    /// Workspace the exact grant is bound to. Captured at classify time.
    pub workspace_root: PathBuf,
    /// Fresh per request (stint 1498): the consent guard arms on this, never
    /// on the request's content, so a repeated request re-arms.
    pub request_id: u64,
    /// The effect to apply once allowed — owns the transport's reply channel.
    action: ConsentAction,
}

/// The terminal effect a parked [`PendingEventConsent`] performs once the user
/// allows. Each variant owns the transport's live `reply` channel, fired from
/// [`HostSubscriptionService::resolve_consent`].
enum ConsentAction {
    Subscribe {
        payload_mode: PayloadMode,
        trigger_mode: TriggerMode,
        resource_id: Option<String>,
        /// Who asked, as classified; the delivery permit is minted from it
        /// once the person allows.
        authority: SubscriberAuthority,
        /// The pane ceiling captured at admission. Consent combines it with
        /// the current profile posture.
        ceiling: Option<PermissionPosture>,
        cancelled: Option<Box<dyn Fn() -> bool + Send>>,
        reply: SyncSender<HostSubscribeReply>,
    },
    Publish {
        connection: Option<crate::platform::ipc::IpcStream>,
        publish: PublishAction,
        /// Pane the emitting agent lives in (host-stamped); recorded on emitted
        /// events. `0` when the connection had no pane context.
        pane_id: u64,
        /// The pane ceiling captured at admission, as for subscribe.
        ceiling: Option<PermissionPosture>,
        reply: SyncSender<HostPublishReply>,
    },
}

impl ConsentAction {
    fn reject(&self, message: String) {
        match self {
            Self::Subscribe { reply, .. } => {
                let _ = reply.send(HostSubscribeReply::Err { message });
            }
            Self::Publish { reply, .. } => {
                let _ = reply.send(HostPublishReply::Err { message });
            }
        }
    }
}

impl PendingEventConsent {
    pub(crate) fn is_cancelled(&self) -> bool {
        match &self.action {
            ConsentAction::Subscribe { cancelled, .. } => {
                cancelled.as_ref().is_some_and(|cancelled| cancelled())
            }
            ConsentAction::Publish { connection, .. } => connection
                .as_ref()
                .is_some_and(|stream| !crate::platform::ipc::peer_connected(stream)),
        }
    }

    pub(crate) fn queue_id(&self) -> String {
        format!("event-consent-{}", self.request_id)
    }

    /// Each choice is also the exact key the decision guard witnesses.
    pub(crate) fn choices(&self) -> Vec<(ConsentChoice, &'static str)> {
        use crate::broker::principal::{GrantLifetime, RecordOwner};
        let mut choices = vec![(ConsentChoice::AllowOnce, "Allow once")];
        let follows_panes = self.plugin_id == crate::host::pane_lifecycle::PUBLISHER
            && matches!(self.action, ConsentAction::Subscribe { .. });
        match RecordOwner::requester(&self.principal).grant_lifetime() {
            GrantLifetime::Pane => {
                let label = if follows_panes {
                    "Allow following all panes until the requesting pane closes"
                } else {
                    "Allow until this pane closes"
                };
                choices.push((ConsentChoice::AllowPane, label))
            }
            GrantLifetime::Durable => {
                let label = if follows_panes {
                    "Always allow following all panes in this workspace"
                } else {
                    "Always allow in this workspace"
                };
                choices.push((ConsentChoice::AllowAlways, label))
            }
            // No standing grant is recorded for an outside process.
            GrantLifetime::Session => {}
        }
        choices.push((ConsentChoice::Deny, "Deny"));
        choices
    }

    pub(crate) fn ask(&self) -> crate::broker::ask::Ask {
        use crate::broker::ask::{Ask, Lifetime, Scope};
        let (tool, resource, payload) = match &self.action {
            ConsentAction::Subscribe {
                resource_id,
                payload_mode,
                ..
            } => (
                "event.subscribe",
                resource_id.as_deref(),
                Some(payload_mode),
            ),
            ConsentAction::Publish {
                publish: PublishAction::Declare(_),
                ..
            } => ("events.declare", None, None),
            ConsentAction::Publish {
                publish: PublishAction::Emit(event),
                ..
            } => ("events.emit", Some(event.resource_id.as_str()), None),
        };
        let mut args = vec![("plugin".into(), self.plugin_id.clone())];
        args.extend(
            self.event_names
                .iter()
                .map(|name| ("stream".into(), name.clone())),
        );
        if let Some(resource) = resource {
            let key = if self.plugin_id == crate::host::pane_lifecycle::PUBLISHER {
                "pane"
            } else {
                "resource"
            };
            args.push((key.into(), resource.into()));
        }
        if let Some(mode) = payload {
            args.push(("payload".into(), format!("{mode:?}")));
        }
        let mut ask = Ask::new(vec![Scope::Use {
            tool: tool.into(),
            args,
        }]);
        ask.lifetimes = self
            .choices()
            .iter()
            .filter_map(|(choice, _)| match choice {
                ConsentChoice::AllowOnce => Some(Lifetime::Once),
                ConsentChoice::AllowPane => Some(Lifetime::Pane),
                ConsentChoice::AllowAlways => Some(Lifetime::Standing),
                ConsentChoice::Deny => None,
            })
            .collect();
        ask
    }

    pub(crate) fn description(&self) -> String {
        if let ConsentAction::Subscribe { resource_id, .. } = &self.action {
            if self.plugin_id == crate::host::pane_lifecycle::PUBLISHER
                && self.event_names == [crate::host::pane_lifecycle::STREAM]
            {
                return match resource_id {
                    Some(id) => format!(
                        "follow status changes in pane {}",
                        crate::host::guest_text::escape_untrusted(id, false)
                    ),
                    None => "follow pane status changes".to_owned(),
                };
            }
        }
        format!(
            "{} {}",
            self.action_verb(),
            crate::host::guest_text::escape_untrusted(&self.plugin_id, false)
        )
    }

    /// A stale scope must end a parked request even when nobody opens it.
    pub(crate) fn reject_stale(&self) -> bool {
        let Some(error) = self.admitted.as_ref().and_then(|a| a.current().err()) else {
            return false;
        };
        log::info!(
            "event_subscriptions: withdrew request {}: {error}",
            self.request_id
        );
        self.action.reject(format!(
            "consent no longer applies: {}",
            error.request_error()
        ));
        true
    }

    /// Verb for the consent modal copy: readers subscribe, publishers emit.
    pub fn action_verb(&self) -> &'static str {
        match self.action {
            ConsentAction::Subscribe { .. } => "read",
            ConsentAction::Publish { .. } => "publish to",
        }
    }
}

/// A CLI/agent request to *publish* to the event bus: declare stream schemas
/// under a plugin-id namespace, or emit an event on a declared stream. Handed
/// from a transport connection thread to the UI thread, which owns the grant
/// store and broker gate. Identity is host-stamped from the pane, never taken
/// from a CLI argument (anti-spoof, symmetrical to [`HostSubscribeRequest`]).
pub struct HostPublishRequest {
    /// A CLI that timed out or went away cannot leave a publish behind.
    pub connection: Option<crate::platform::ipc::IpcStream>,
    /// App-id namespace to declare/emit under.
    pub plugin_id: String,
    pub action: PublishAction,
    /// Pane id stamped by the host PTY env (`PLEXI_PANE_ID`).
    pub from_pane_id: Option<u64>,
    /// Trusted host-transport override for the actor id (e.g. the host MCP
    /// server). Never sourced from an untrusted client argument.
    pub subscriber_override: Option<String>,
    /// Workspace for broker posture evaluation — see
    /// [`HostSubscribeRequest::workspace_root_override`]; same contract,
    /// publish twin.
    pub workspace_root_override: Option<PathBuf>,
    /// Context id under which the declared/emitted stream is owned — see
    /// [`HostSubscribeRequest::context_id_override`]; same contract, publish
    /// twin. Stamped onto every `PluginEventRecord`/stream declaration this
    /// request produces.
    pub context_id_override: Option<u64>,
    /// See [`HostSubscribeRequest::socket_caller`]; same contract, publish
    /// twin.
    pub socket_caller: Option<crate::broker::caller::SocketCaller>,
    pub reply: SyncSender<HostPublishReply>,
}

/// What a [`HostPublishRequest`] does to the timeline once allowed.
pub enum PublishAction {
    /// Register stream schemas — routes to [`PluginTimeline::declare_streams`].
    Declare(Vec<EventStreamDecl>),
    /// Record + fan out one event — routes to [`PluginTimeline::record_event`].
    Emit(Box<EmittedEvent>),
}

/// The UI thread's answer to a [`HostPublishRequest`].
pub enum HostPublishReply {
    Ok {
        /// Human-readable result, e.g. `"declared stream(s): probe.tick"`.
        detail: String,
        /// The recorded event id (emit only; `None` for declare).
        event_id: Option<u64>,
    },
    Err {
        message: String,
    },
}

/// The user's answer to a [`PendingEventConsent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsentChoice {
    /// Record the subscription for this connection only; ask again next time.
    AllowOnce,
    /// Record a standing grant for this pane incarnation.
    AllowPane,
    /// Record a persistent `Allow` grant, then subscribe.
    AllowAlways,
    /// Refuse; the transport gets a permission-denied error.
    Deny,
}

impl ConsentChoice {
    pub(crate) fn decision_key(self) -> &'static str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowPane => "allow_pane",
            Self::AllowAlways => "allow_always",
            Self::Deny => "deny",
        }
    }
}

/// The UI thread's answer to a [`HostSubscribeRequest`].
pub enum HostSubscribeReply {
    Ok {
        subscription_id: String,
        subscriber_type: ActorType,
        subscriber_id: String,
    },
    Err {
        message: String,
    },
}

/// Host-level subscription service for non-plugin actors (CLI agents reading
/// subprocess stdout, host MCP clients). Evaluates against the profile's one
/// live grant store (the permission monitor's, so a revoke there is seen at
/// once) under the posture loaded from the profile dir, and holds a clone of
/// the global timeline handle.
///
/// Every transport routes through this so the host has one event permission
/// model, one delivery queue, and one disconnect-cleanup path. The service
/// stamps subscriber identity from host-trusted state; callers never pass an
/// identity sourced from untrusted CLI arguments.
pub struct HostSubscriptionService {
    monitor: Arc<crate::broker::gate::PermissionMonitor>,
    posture: Option<PermissionPosture>,
    timeline: Arc<Mutex<PluginTimeline>>,
}

impl HostSubscriptionService {
    /// Load the host grant store + posture from `config_dir` and bind the
    /// service to `timeline` (the global timeline in production).
    ///
    /// Deliberately takes no workspace/context — stint 0724 Phase D removed
    /// the service-wide `workspace_root` field that used to be captured once
    /// at host startup (`active_workspace_root()`/cwd) and silently applied
    /// to every request regardless of which context the caller actually
    /// lives in. Every request now carries its own resolved
    /// `workspace_root_override`/`context_id_override` (or, for the raw CLI
    /// socket path, is resolved per-request by the caller from
    /// `PlexiApp::origin_for_pane` before it reaches this service) — there is
    /// no ambient fallback.
    pub fn new(config_dir: &Path, timeline: Arc<Mutex<PluginTimeline>>) -> Self {
        // Host only (stint 1291); elsewhere no grants, so every stream asks.
        let monitor = crate::broker::gate::PermissionMonitor::for_profile(config_dir)
            .unwrap_or_else(|error| {
                log::error!("HostSubscriptionService: no grant store: {error}");
                crate::broker::gate::PermissionMonitor::ephemeral()
            });
        let posture = PermissionPosture::load_from_config(config_dir);
        log::info!(
            "HostSubscriptionService: {} grant record(s), posture={}",
            monitor.grant_store().records().len(),
            posture.is_some()
        );
        Self {
            monitor,
            posture,
            timeline,
        }
    }

    /// Construct a service with grant fixtures and a timeline for tests,
    /// bypassing disk loading.
    #[cfg(test)]
    pub fn new_for_test(
        grants: impl IntoIterator<Item = GrantRecord>,
        timeline: Arc<Mutex<PluginTimeline>>,
    ) -> Self {
        let monitor = crate::broker::gate::PermissionMonitor::ephemeral();
        monitor.seed_grants_for_test(grants, crate::broker::gate::TestGrantSeed::Live);
        Self {
            monitor,
            posture: None,
            timeline,
        }
    }

    /// The live grant store this service evaluates against.
    #[cfg(test)]
    pub(crate) fn monitor(&self) -> &Arc<crate::broker::gate::PermissionMonitor> {
        &self.monitor
    }

    /// Reload posture from disk before evaluating a fresh subscription. The
    /// grants are the monitor's live store and need no reload.
    pub fn reload(&mut self, config_dir: &Path) {
        match PermissionPosture::read_from_config(config_dir) {
            Ok(posture) => self.posture = posture,
            Err(error) => {
                log::warn!("event_subscriptions: reload retained the last valid posture: {error}")
            }
        }
    }

    fn posture_with_ceiling(
        &self,
        ceiling: Option<&PermissionPosture>,
    ) -> Option<PermissionPosture> {
        match (&self.posture, ceiling) {
            (Some(host), Some(pane)) => Some(host.clone().restricted_by(pane)),
            (host, None) => host.clone(),
            (None, Some(pane)) => Some(pane.clone()),
        }
    }

    /// Allow a parent pane to watch its spawned child's lifecycle events.
    pub fn allow_parent_child_lifecycle(
        &mut self,
        parent: &crate::broker::principal::PanePrincipal,
        child_pane_id: u64,
        workspace_root: &Path,
    ) {
        self.monitor
            .record_child_lifecycle_allow(parent, child_pane_id, workspace_root);
    }

    /// Resolve host-stamped identity, validate the requested streams are
    /// declared, and run the broker check. The single host entry point both
    /// transports' UI-thread drain calls. Consumes the request so a deferred
    /// `Ask` can move the live `reply` channel into the returned
    /// [`PendingEventConsent`].
    ///
    /// - `Allow` → record the subscription and send `Ok` on `req.reply` now.
    /// - `Deny` / undeclared stream → send `Err` on `req.reply` now.
    /// - `Ask` → record nothing, send nothing; return `Some(consent)` for the
    ///   caller to park in the attention queue. The reply fires later from
    ///   [`Self::resolve_consent`].
    ///
    /// Returns `None` whenever the request was answered immediately.
    pub fn classify_subscribe_request(
        &self,
        req: HostSubscribeRequest,
    ) -> Option<PendingEventConsent> {
        if req.cancelled.as_ref().is_some_and(|cancelled| cancelled()) {
            return None;
        }
        let subscriber = req.principal.clone();
        if let Principal::Pane(owner) = &subscriber {
            let live = req
                .subscriber_authority
                .admitted()
                .map(|scope| scope.current().map(|live| live.principal()))
                .transpose();
            let refusal = match live {
                Ok(Some(current)) if &current == owner => None,
                Ok(_) => Some("missing live subscriber authority".into()),
                Err(error) => Some(error.request_error()),
            };
            if let Some(message) = refusal {
                log::info!("event_subscriptions: refused subscription: {message}");
                let _ = req.reply.send(HostSubscribeReply::Err { message });
                return None;
            }
        }
        let subscriber_type = subscriber.actor_type();
        let broker_actor_id = subscriber.actor_id().to_owned();
        let subscriber_id = req
            .subscriber_override
            .clone()
            .unwrap_or_else(|| broker_actor_id.clone());
        // Viewer context for reachability and stream-declaration scoping —
        // stint 0724 Phase D. `0` matches no real context (mirrors
        // `AgentHost`'s pre-attach sentinel) and is only reached when the
        // caller has no resolvable pane at all.
        let subscriber_context_id = req.context_id_override.unwrap_or(0);
        // Reject undeclared streams before involving the broker so the client
        // gets a precise error instead of a generic permission denial. Scoped
        // to the subscriber's own context: a stream declared only in a
        // different context is, correctly, "not declared" from here — no
        // cross-context grant exists yet to make it visible.
        let undeclared: Vec<String> = req
            .event_names
            .iter()
            .filter(|n| {
                !self.stream_is_declared(subscriber_context_id, &req.publisher_plugin_id, n)
            })
            .cloned()
            .collect();
        if !undeclared.is_empty() {
            let _ = req.reply.send(HostSubscribeReply::Err {
                message: format!(
                    "plugin '{}' has not declared stream(s): {}",
                    req.publisher_plugin_id,
                    undeclared.join(", ")
                ),
            });
            return None;
        }
        // "All streams" is the declared, reachable members now, each
        // authorized as itself: a `plugin::*` grant cannot stand in for a
        // member's decision, and a stream declared later needs its own
        // admission (stint 1632).
        let mut req = req;
        if req.event_names.is_empty() {
            req.event_names = self
                .timeline
                .lock()
                .unwrap()
                .declared_stream_names(subscriber_context_id, &req.publisher_plugin_id);
            log::info!(
                "event_subscriptions: all-streams request for '{}' expanded to {:?}",
                req.publisher_plugin_id,
                req.event_names
            );
        }
        let ceiling = match req.subscriber_authority.ceiling() {
            Ok(ceiling) => ceiling,
            Err(message) => {
                log::info!("event_subscriptions: refused {subscriber_id}: {message}");
                let _ = req.reply.send(HostSubscribeReply::Err { message });
                return None;
            }
        };
        let posture = self.posture_with_ceiling(ceiling.as_ref());
        // An empty expansion authorizes zero deliveries.
        let admitted = if req.event_names.is_empty() {
            Ok(crate::broker::permit::Coverage::new(
                Arc::clone(&self.monitor),
                Vec::new(),
            ))
        } else {
            admit_stream_members_for_resource(
                &self.monitor,
                posture.as_ref(),
                req.workspace_root_override.as_deref(),
                &req.publisher_plugin_id,
                &subscriber,
                ActorScope::User,
                Some(self.monitor.session_id()),
                &req.event_names,
                req.resource_id.as_deref(),
                false,
            )
        };
        match admitted {
            Ok(coverage) => {
                let permit = match mint_delivery_permit(
                    &req.subscriber_authority,
                    subscriber_type,
                    &subscriber_id,
                    &req.publisher_plugin_id,
                    coverage,
                ) {
                    Ok(permit) => permit,
                    Err(message) => {
                        log::info!("event_subscriptions: refused {subscriber_id}: {message}");
                        let _ = req.reply.send(HostSubscribeReply::Err { message });
                        return None;
                    }
                };
                let subscription_id = record_subscription(
                    &self.timeline,
                    &req.publisher_plugin_id,
                    subscriber_type,
                    &subscriber_id,
                    subscriber_context_id,
                    req.event_names,
                    req.payload_mode,
                    req.trigger_mode,
                    req.resource_id,
                    GrantDuration::Session,
                    permit,
                );
                if req
                    .reply
                    .send(HostSubscribeReply::Ok {
                        subscription_id,
                        subscriber_type,
                        subscriber_id: subscriber_id.clone(),
                    })
                    .is_err()
                {
                    self.timeline
                        .lock()
                        .unwrap()
                        .clear_subscriber(subscriber_type, &subscriber_id);
                    log::info!(
                        "event_subscriptions: disconnected before approval reply: {subscriber_id}"
                    );
                }
                None
            }
            Err(Decision::Deny) => {
                let _ = req.reply.send(HostSubscribeReply::Err {
                    message: "blocked by broker: deny".to_string(),
                });
                None
            }
            Err(_) => {
                log::info!(
                    "event_subscriptions: subscription to '{}' for {subscriber_type:?} \
                     '{subscriber_id}' awaiting user consent",
                    req.publisher_plugin_id
                );
                Some(PendingEventConsent {
                    request_id: crate::broker::consent::next_consent_request_id(),
                    subscriber_type,
                    subscriber_id,
                    principal: subscriber.clone(),
                    plugin_id: req.publisher_plugin_id,
                    event_names: req.event_names,
                    admitted: req.subscriber_authority.admitted(),
                    subscriber_context_id,
                    workspace_root: req.workspace_root_override.clone().unwrap_or_default(),
                    action: ConsentAction::Subscribe {
                        payload_mode: req.payload_mode,
                        trigger_mode: req.trigger_mode,
                        resource_id: req.resource_id,
                        authority: req.subscriber_authority,
                        ceiling,
                        cancelled: req.cancelled,
                        reply: req.reply,
                    },
                })
            }
        }
    }

    /// Answer a parked [`PendingEventConsent`] with the user's decision. On
    /// `AllowAlways`, persist an `Allow` grant for every target so future
    /// subscribes pass without prompting; on `AllowOnce`, record only the
    /// session subscription. Fires the transport's reply either way. If the
    /// transport already gave up (its `reply` receiver dropped), the freshly
    /// recorded subscription is rolled back so no orphan accumulates deliveries.
    /// A test standing in for the click on the consent dialog.
    #[cfg(test)]
    pub fn resolve_consent(&mut self, consent: PendingEventConsent, choice: ConsentChoice) {
        let evidence = crate::broker::consent::DecisionEvidence::for_test(
            &consent.request_id.to_string(),
            choice.decision_key(),
        );
        self.resolve_consent_decided(consent, choice, Some(evidence));
    }

    /// Settle one consent. Standing grants require the dialog's evidence.
    pub(crate) fn resolve_consent_decided(
        &mut self,
        consent: PendingEventConsent,
        choice: ConsentChoice,
        evidence: Option<crate::broker::consent::DecisionEvidence>,
    ) {
        if consent.is_cancelled() {
            return;
        }
        let PendingEventConsent {
            request_id,
            subscriber_type,
            subscriber_id,
            principal,
            plugin_id,
            event_names,
            admitted,
            subscriber_context_id,
            workspace_root,
            action,
        } = consent;
        let owner = crate::broker::principal::RecordOwner::requester(&principal);
        let lifetime = owner.grant_lifetime();
        use crate::broker::principal::GrantLifetime;
        if (lifetime == GrantLifetime::Pane && choice == ConsentChoice::AllowAlways)
            || (lifetime != GrantLifetime::Pane && choice == ConsentChoice::AllowPane)
        {
            action.reject("the selected duration does not apply to this requester".to_string());
            return;
        }
        // An outside process's legacy Always choice applies to this use.
        let choice = if lifetime == GrantLifetime::Session && choice == ConsentChoice::AllowAlways {
            ConsentChoice::AllowOnce
        } else {
            choice
        };
        // Consent applies to the scope the request was admitted under.
        if let Some(stale) = admitted.as_ref().and_then(|a| a.current().err()) {
            log::info!("event_subscriptions: consent for '{subscriber_id}' refused: {stale}");
            action.reject(format!(
                "consent no longer applies: {}",
                stale.request_error()
            ));
            return;
        }

        let posture = if choice == ConsentChoice::Deny {
            None
        } else {
            let monitor = Arc::clone(&self.monitor);
            if let Some(profile) = monitor.profile_dir() {
                self.reload(profile);
            }
            let (operation, targets, resource_id, posture) = match &action {
                ConsentAction::Subscribe {
                    ceiling,
                    resource_id,
                    ..
                } => (
                    "event.subscribe",
                    subscription_targets(&plugin_id, &event_names),
                    resource_id.as_deref(),
                    self.posture_with_ceiling(ceiling.as_ref()),
                ),
                ConsentAction::Publish { ceiling, .. } => (
                    "event.publish",
                    publish_targets(&plugin_id, &event_names),
                    None,
                    self.posture_with_ceiling(ceiling.as_ref()),
                ),
            };
            let decision = inspect_targets(
                &monitor,
                posture.as_ref(),
                &workspace_root,
                &principal,
                ActorScope::User,
                &targets,
                resource_id,
            );
            if decision == Decision::Deny {
                log::info!(
                    "event_subscriptions: {operation} consent for '{subscriber_id}' -> \
                     '{plugin_id}' refused by current broker policy"
                );
                action.reject("blocked by broker: deny".to_string());
                return;
            }
            if matches!(
                choice,
                ConsentChoice::AllowAlways | ConsentChoice::AllowPane
            ) {
                let saved = (|| {
                    let evidence = evidence
                        .as_ref()
                        .ok_or("a standing grant needs the person's decision")?
                        .admit(&request_id.to_string(), choice.decision_key())?;
                    monitor.save_event_grants(
                        &principal,
                        &workspace_root,
                        &targets,
                        lifetime.standing_duration(),
                        evidence,
                    )
                })();
                if let Err(message) = saved {
                    log::info!("event_subscriptions: grant for {owner} refused: {message}");
                    action.reject(message);
                    return;
                }
            }
            posture
        };
        let scope = choice.decision_key();

        match action {
            ConsentAction::Subscribe {
                payload_mode,
                trigger_mode,
                resource_id,
                authority,
                reply,
                ..
            } => {
                if choice == ConsentChoice::Deny {
                    log::info!(
                        "event_subscriptions: user denied subscription for {subscriber_type:?} \
                         '{subscriber_id}' -> '{plugin_id}'"
                    );
                    let _ = reply.send(HostSubscribeReply::Err {
                        message: "subscription denied by user".to_string(),
                    });
                    return;
                }
                let admitted = admit_stream_members_for_resource(
                    &self.monitor,
                    posture.as_ref(),
                    Some(&workspace_root),
                    &plugin_id,
                    &principal,
                    ActorScope::User,
                    Some(self.monitor.session_id()),
                    &event_names,
                    resource_id.as_deref(),
                    choice == ConsentChoice::AllowOnce,
                )
                .map_err(|decision| {
                    format!(
                        "the consent does not cover this subscription ({})",
                        decision.as_str()
                    )
                });
                let permit = match admitted.and_then(|coverage| {
                    mint_delivery_permit(
                        &authority,
                        subscriber_type,
                        &subscriber_id,
                        &plugin_id,
                        coverage,
                    )
                }) {
                    Ok(permit) => permit,
                    Err(message) => {
                        log::info!(
                            "event_subscriptions: consent for '{subscriber_id}' refused: {message}"
                        );
                        let _ = reply.send(HostSubscribeReply::Err { message });
                        return;
                    }
                };
                let subscription_id = record_subscription(
                    &self.timeline,
                    &plugin_id,
                    subscriber_type,
                    &subscriber_id,
                    subscriber_context_id,
                    event_names,
                    payload_mode,
                    trigger_mode,
                    resource_id,
                    GrantDuration::Session,
                    permit,
                );
                if reply
                    .send(HostSubscribeReply::Ok {
                        subscription_id,
                        subscriber_type,
                        subscriber_id: subscriber_id.clone(),
                    })
                    .is_err()
                {
                    let (subs, drops) = self
                        .timeline
                        .lock()
                        .unwrap()
                        .clear_subscriber(subscriber_type, &subscriber_id);
                    log::warn!(
                        "event_subscriptions: consented subscriber '{subscriber_id}' already \
                         disconnected; rolled back {subs} subscription(s), {drops} queued \
                         delivery(ies)"
                    );
                } else {
                    log::info!(
                        "event_subscriptions: user allowed ({scope}) subscription for \
                         {subscriber_type:?} '{subscriber_id}' -> '{plugin_id}'"
                    );
                }
            }
            ConsentAction::Publish {
                publish,
                pane_id,
                reply,
                ..
            } => {
                if choice == ConsentChoice::Deny {
                    log::info!(
                        "event_subscriptions: user denied publish for {subscriber_type:?} \
                         '{subscriber_id}' -> '{plugin_id}'"
                    );
                    let _ = reply.send(HostPublishReply::Err {
                        message: "publish denied by user".to_string(),
                    });
                    return;
                }
                if let Err(decision) = admit_targets(
                    &self.monitor,
                    posture.as_ref(),
                    Some(&workspace_root),
                    &principal,
                    ActorScope::User,
                    Some(self.monitor.session_id()),
                    "event.publish",
                    &publish_targets(&plugin_id, &event_names),
                    None,
                    choice == ConsentChoice::AllowOnce,
                ) {
                    let message = format!(
                        "the consent does not cover this publish ({})",
                        decision.as_str()
                    );
                    log::info!(
                        "event_subscriptions: consent for '{subscriber_id}' refused: {message}"
                    );
                    let _ = reply.send(HostPublishReply::Err { message });
                    return;
                }
                let outcome = Self::perform_publish(
                    &self.timeline,
                    subscriber_context_id,
                    &plugin_id,
                    pane_id,
                    publish,
                );
                let summary = match &outcome {
                    HostPublishReply::Ok { detail, .. } => detail.clone(),
                    HostPublishReply::Err { message } => format!("failed: {message}"),
                };
                // A dropped receiver means the transport already gave up (e.g.
                // the CLI's 120s consent wait expired). An emit is irreversible
                // once recorded, so unlike the subscribe path there is nothing
                // to roll back — surface it so a publish applied after the client
                // disconnected is not silent.
                if reply.send(outcome).is_err() {
                    log::warn!(
                        "event_subscriptions: consented publisher '{subscriber_id}' already \
                         disconnected; the {scope} publish to '{plugin_id}' was still applied \
                         ({summary})"
                    );
                } else {
                    log::info!(
                        "event_subscriptions: user allowed ({scope}) publish for \
                         {subscriber_type:?} '{subscriber_id}' -> '{plugin_id}' ({summary})"
                    );
                }
            }
        }
    }

    /// Resolve host-stamped identity, (for emit) reject an undeclared stream,
    /// broker-gate on `TargetType::PluginEventStream`, and — on `Allow` — apply the
    /// publish to the timeline now. The publish twin of
    /// [`Self::classify_subscribe_request`].
    ///
    /// - `Allow` → declare/emit now and send the reply on `req.reply`.
    /// - `Deny` / undeclared stream → send `Err` on `req.reply` now.
    /// - `Ask` → apply nothing; return `Some(consent)` for the caller to park.
    ///
    /// Returns `None` whenever the request was answered immediately.
    pub fn classify_publish_request(
        &self,
        mut req: HostPublishRequest,
    ) -> Option<PendingEventConsent> {
        if req
            .connection
            .as_ref()
            .is_some_and(|stream| !crate::platform::ipc::peer_connected(stream))
        {
            log::info!("event_subscriptions: publisher disconnected before admission");
            return None;
        }
        let publisher = match &req.socket_caller {
            Some(caller) => caller.principal(),
            None => req.subscriber_override.as_ref().and_then(Principal::agent),
        };
        let Some(publisher) = publisher else {
            log::info!("event_subscriptions: publish refused without a live requester");
            let _ = req.reply.send(HostPublishReply::Err {
                message: "missing publisher authority".into(),
            });
            return None;
        };
        let actor_type = publisher.actor_type();
        let actor_id = publisher.actor_id().to_owned();
        // Host-stamp the emitter identity so an event's provenance is the
        // agent/pane, never the plugin-id namespace it publishes under.
        if let PublishAction::Emit(ev) = &mut req.action {
            ev.actor_id = Some(actor_id.clone());
        }
        // Owning context for the declared/emitted stream — stint 0724 Phase
        // D. `0` matches no real context, reached only when the caller has
        // no resolvable pane.
        let context_id = req.context_id_override.unwrap_or(0);
        // Stream names this request touches — the broker targets and the label.
        let event_names: Vec<String> = match &req.action {
            PublishAction::Declare(decls) => decls.iter().map(|d| d.name.clone()).collect(),
            PublishAction::Emit(ev) => vec![ev.event.clone()],
        };
        // Reject an emit on an undeclared stream before the broker so the client
        // gets a precise error and the user is never prompted for a doomed emit
        // (mirrors the subscribe undeclared-stream check). Scoped to this
        // request's own context, matching what `record_event` will enforce.
        if let PublishAction::Emit(ev) = &req.action {
            if !self.stream_is_declared(context_id, &req.plugin_id, &ev.event) {
                let _ = req.reply.send(HostPublishReply::Err {
                    message: format!(
                        "plugin '{}' has not declared stream '{}' in this context — declare it first",
                        req.plugin_id, ev.event
                    ),
                });
                return None;
            }
        }
        // A pane publishes under the scope revision its request was admitted
        // at and within its own ceiling, as its subscribe does.
        let admitted = req
            .socket_caller
            .as_ref()
            .and_then(crate::broker::caller::SocketCaller::pane)
            .map(crate::broker::caller::PaneCaller::admitted_scope);
        let ceiling = match admitted.clone().map(SubscriberAuthority::Pane) {
            Some(authority) => authority.ceiling(),
            None => Ok(None),
        };
        let ceiling = match ceiling {
            Ok(ceiling) => ceiling,
            Err(message) => {
                log::info!("event_subscriptions: publish refused for '{actor_id}': {message}");
                let _ = req.reply.send(HostPublishReply::Err { message });
                return None;
            }
        };
        let posture = self.posture_with_ceiling(ceiling.as_ref());
        let admission = admit_targets(
            &self.monitor,
            posture.as_ref(),
            req.workspace_root_override.as_deref(),
            &publisher,
            ActorScope::User,
            Some(self.monitor.session_id()),
            "event.publish",
            &publish_targets(&req.plugin_id, &event_names),
            None,
            false,
        );
        let pane_id = req.from_pane_id.unwrap_or(0);
        match admission {
            Ok(_) => {
                let outcome = Self::perform_publish(
                    &self.timeline,
                    context_id,
                    &req.plugin_id,
                    pane_id,
                    req.action,
                );
                let _ = req.reply.send(outcome);
                None
            }
            Err(Decision::Deny) => {
                log::info!(
                    "event_subscriptions: publish to '{}' for {actor_type:?} '{actor_id}' \
                     refused by broker",
                    req.plugin_id
                );
                let _ = req.reply.send(HostPublishReply::Err {
                    message: "blocked by broker: deny".to_string(),
                });
                None
            }
            Err(_) => {
                log::info!(
                    "event_subscriptions: publish to '{}' for {actor_type:?} '{actor_id}' \
                     awaiting user consent",
                    req.plugin_id
                );
                Some(PendingEventConsent {
                    request_id: crate::broker::consent::next_consent_request_id(),
                    subscriber_type: actor_type,
                    // Publish is one-shot with no long-poll, so routing and
                    // authorization identity are the same emitter id.
                    principal: publisher,
                    subscriber_id: actor_id,
                    plugin_id: req.plugin_id,
                    event_names,
                    admitted,
                    subscriber_context_id: context_id,
                    workspace_root: req.workspace_root_override.clone().unwrap_or_default(),
                    action: ConsentAction::Publish {
                        connection: req.connection,
                        publish: req.action,
                        pane_id,
                        ceiling,
                        reply: req.reply,
                    },
                })
            }
        }
    }

    /// Apply a [`PublishAction`] to the timeline, translating the timeline's
    /// `Result` into a [`HostPublishReply`]. Performs no broker check — the
    /// caller has already established consent.
    fn perform_publish(
        timeline: &Arc<Mutex<PluginTimeline>>,
        context_id: u64,
        plugin_id: &str,
        pane_id: u64,
        action: PublishAction,
    ) -> HostPublishReply {
        let mut timeline = timeline.lock().unwrap();
        match action {
            PublishAction::Declare(decls) => {
                match timeline.declare_streams(context_id, plugin_id, decls) {
                    Ok(names) => HostPublishReply::Ok {
                        detail: format!("declared stream(s): {}", names.join(", ")),
                        event_id: None,
                    },
                    Err(message) => HostPublishReply::Err { message },
                }
            }
            PublishAction::Emit(ev) => {
                match timeline.record_event(context_id, plugin_id, pane_id, *ev) {
                    Ok(outcome) => HostPublishReply::Ok {
                        detail: format!(
                            "recorded event {} ({} delivery(ies) queued)",
                            outcome.event_id, outcome.deliveries_queued
                        ),
                        event_id: Some(outcome.event_id),
                    },
                    Err(message) => HostPublishReply::Err { message },
                }
            }
        }
    }

    /// Whether `plugin_id` has declared `stream_name`. Used to reject subscribe
    /// requests for undeclared streams before they reach the broker.
    pub fn stream_is_declared(&self, context_id: u64, plugin_id: &str, stream_name: &str) -> bool {
        self.timeline
            .lock()
            .unwrap()
            .has_stream(context_id, plugin_id, stream_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::{ActorScope, Decision, GrantRecord, GrantSource};
    use crate::host::plugin_timeline::EmittedEvent;
    use plexi_protocol::{EventStreamDecl, PluginEventActor};

    /// Fixed owning/viewer context for tests that don't exercise
    /// cross-context behavior (that's `plugin_timeline.rs`'s job) — keeps every
    /// existing same-context assertion unchanged.
    const CTX: u64 = 1;

    fn allow_pane(
        scope: &crate::host::plugin_timeline::AdmittedScope,
        target: &str,
    ) -> GrantRecord {
        GrantRecord::event_stream_allow(
            &Principal::Pane(scope.authority.principal()),
            ActorScope::User,
            target,
            Path::new("/tmp/ws"),
            GrantDuration::Always,
            GrantSource::User,
            None,
        )
    }

    fn allow_grant(actor_id: &str, target_id: &str) -> GrantRecord {
        GrantRecord::event_stream_allow(
            &crate::broker::principal::Principal::agent(actor_id).unwrap(),
            ActorScope::User,
            target_id,
            Path::new("/tmp/ws"),
            GrantDuration::Always,
            GrantSource::User,
            None,
        )
    }

    fn timeline_with_stream() -> Arc<Mutex<PluginTimeline>> {
        let mut t = PluginTimeline::default();
        t.declare_streams(
            CTX,
            "event-probe",
            vec![EventStreamDecl {
                name: "probe.tick".to_string(),
                schema: serde_json::json!({"type": "object"}),
                description: None,
            }],
        )
        .unwrap();
        Arc::new(Mutex::new(t))
    }

    fn profile_with_event_deny(target: &str) -> tempfile::TempDir {
        let profile = tempfile::tempdir().unwrap();
        write_event_deny(profile.path(), target);
        profile
    }

    fn write_event_deny(profile: &Path, target: &str) {
        std::fs::write(
            profile.join("config.toml"),
            format!("[permissions]\ndefault_posture = \"ask\"\ndeny = [\"{target}\"]\n"),
        )
        .unwrap();
    }

    #[test]
    fn profile_posture_denies_subscribe_with_stored_allow() {
        let profile = profile_with_event_deny("event-probe::probe.tick");
        let timeline = timeline_with_stream();
        let service = HostSubscriptionService::new(profile.path(), Arc::clone(&timeline));
        service.monitor().seed_grants_for_test(
            [allow_grant("event-test", "event-probe::probe.tick")],
            crate::broker::gate::TestGrantSeed::Seal,
        );
        let (request, reply) =
            subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
        assert!(service.classify_subscribe_request(request).is_none());
        assert!(
            matches!(
                reply.recv().unwrap(),
                HostSubscribeReply::Err { message } if message == "blocked by broker: deny"
            ),
            "profile deny must override the stored subscribe allow"
        );
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
    }

    #[test]
    fn profile_posture_denies_subscribe_under_pane_ceiling() {
        let profile = profile_with_event_deny("event-probe::probe.tick");
        let timeline = timeline_with_stream();
        let service = HostSubscriptionService::new(profile.path(), Arc::clone(&timeline));
        let admitted = pane_scope(7, &[]);
        service.monitor().seed_grants_for_test(
            [allow_pane(&admitted, "event-probe::probe.tick")],
            crate::broker::gate::TestGrantSeed::Live,
        );
        let (mut request, reply) =
            subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
        request.principal = Principal::Pane(admitted.authority.principal());
        request.subscriber_authority = SubscriberAuthority::Pane(admitted);

        assert!(service.classify_subscribe_request(request).is_none());
        assert!(
            matches!(
                reply.recv().unwrap(),
                HostSubscribeReply::Err { message } if message == "blocked by broker: deny"
            ),
            "profile deny must survive the meet with the pane ceiling"
        );
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
    }

    #[test]
    fn profile_posture_denies_publish_with_stored_allow() {
        let profile = profile_with_event_deny("publish:event-probe::probe.tick");
        let timeline = timeline_with_stream();
        let service = HostSubscriptionService::new(profile.path(), Arc::clone(&timeline));
        service.monitor().seed_grants_for_test(
            [allow_grant("event-test", "publish:event-probe::probe.tick")],
            crate::broker::gate::TestGrantSeed::Seal,
        );
        let (request, reply) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(1))),
            None,
        );

        assert!(service.classify_publish_request(request).is_none());
        assert!(
            matches!(
                reply.recv().unwrap(),
                HostPublishReply::Err { message } if message == "blocked by broker: deny"
            ),
            "profile deny must override the stored publish allow"
        );
        assert!(timeline.lock().unwrap().events().is_empty());
    }

    fn assert_deny_survives_reload(replace_config: impl FnOnce(&Path)) {
        let target = "event-probe::probe.tick";
        let profile = profile_with_event_deny(target);
        let timeline = timeline_with_stream();
        let mut service = HostSubscriptionService::new(profile.path(), Arc::clone(&timeline));
        service.monitor().seed_grants_for_test(
            [allow_grant("event-test", target)],
            crate::broker::gate::TestGrantSeed::Seal,
        );
        let subscribe = |service: &HostSubscriptionService| {
            let (request, reply) =
                subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
            assert!(service.classify_subscribe_request(request).is_none());
            reply.recv().unwrap()
        };
        assert!(matches!(
            subscribe(&service),
            HostSubscribeReply::Err { message } if message == "blocked by broker: deny"
        ));

        let config = profile.path().join("config.toml");
        replace_config(&config);
        service.reload(profile.path());
        assert!(
            matches!(
                subscribe(&service),
                HostSubscribeReply::Err { message } if message == "blocked by broker: deny"
            ),
            "reload failure must retain the last valid deny"
        );
        assert!(timeline.lock().unwrap().subscriptions().is_empty());

        std::fs::write(config, "font_size = 14.0\n").unwrap();
        service.reload(profile.path());
        assert!(matches!(subscribe(&service), HostSubscribeReply::Ok { .. }));
    }

    #[test]
    fn profile_posture_survives_malformed_config_reload() {
        assert_deny_survives_reload(|path| std::fs::write(path, "[permissions").unwrap());
    }

    #[test]
    fn profile_posture_survives_config_read_failure() {
        assert_deny_survives_reload(|path| std::fs::remove_file(path).unwrap());
    }

    #[test]
    fn profile_posture_deny_added_during_subscribe_consent_wins() {
        let profile = tempfile::tempdir().unwrap();
        let timeline = timeline_with_stream();
        let mut service = HostSubscriptionService::new(profile.path(), Arc::clone(&timeline));
        let (request, reply) =
            subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
        let consent = service
            .classify_subscribe_request(request)
            .expect("subscription should ask for consent");

        write_event_deny(profile.path(), "event-probe::probe.tick");
        service.reload(profile.path());
        service.resolve_consent(consent, ConsentChoice::AllowAlways);

        assert!(
            matches!(
                reply.recv().unwrap(),
                HostSubscribeReply::Err { message } if message == "blocked by broker: deny"
            ),
            "the current deny must win over subscribe consent"
        );
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
        assert!(service.monitor().grant_store().records().is_empty());
    }

    #[test]
    fn profile_posture_deny_added_during_publish_consent_wins() {
        let profile = tempfile::tempdir().unwrap();
        let timeline = timeline_with_stream();
        let mut service = HostSubscriptionService::new(profile.path(), Arc::clone(&timeline));
        let (request, reply) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(1))),
            None,
        );
        let consent = service
            .classify_publish_request(request)
            .expect("publish should ask for consent");

        // No intervening request has reloaded the edit before the click.
        write_event_deny(profile.path(), "publish:event-probe::probe.tick");
        service.resolve_consent(consent, ConsentChoice::AllowOnce);

        assert!(
            matches!(
                reply.recv().unwrap(),
                HostPublishReply::Err { message } if message == "blocked by broker: deny"
            ),
            "the current deny must win over publish consent"
        );
        assert!(timeline.lock().unwrap().events().is_empty());
    }

    /// No grant on file → broker default is `Ask`, which is not `Allow`, so
    /// the subscription is refused and nothing is recorded.
    #[test]
    fn subscribe_refused_without_grant() {
        let timeline = timeline_with_stream();
        let store = crate::broker::GrantStore::default();
        let res = evaluate_and_record_subscription(
            &store,
            None,
            Some(Path::new("/tmp/ws")),
            &timeline,
            "event-probe",
            ActorType::Agent,
            "event-test",
            CTX,
            vec!["probe.tick".to_string()],
            PayloadMode::Full,
            TriggerMode::Conversation,
            None,
            GrantDuration::Session,
        );
        assert_eq!(res, Err(Decision::Ask));
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
    }

    /// An explicit allow grant for the stream → subscription recorded.
    #[test]
    fn subscribe_succeeds_with_grant() {
        let timeline = timeline_with_stream();
        let service = HostSubscriptionService::new_for_test(
            [allow_grant("event-test", "event-probe::probe.tick")],
            Arc::clone(&timeline),
        );
        let res = evaluate_and_record_subscription(
            &service.monitor().grant_store(),
            None,
            Some(Path::new("/tmp/ws")),
            &timeline,
            "event-probe",
            ActorType::Agent,
            "event-test",
            CTX,
            vec!["probe.tick".to_string()],
            PayloadMode::Full,
            TriggerMode::Conversation,
            None,
            GrantDuration::Session,
        );
        let sub_id = res.expect("grant present, subscription should record");
        assert!(sub_id.starts_with("sub-"));
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);
    }

    fn granted_service(timeline: Arc<Mutex<PluginTimeline>>) -> HostSubscriptionService {
        // Grant both the pane-derived (CLI) and override (MCP) identities, for
        // both read (subscribe) and write (publish) targets — the two are
        // distinct grant targets and never satisfy each other.
        HostSubscriptionService::new_for_test(
            [
                allow_grant("event-test", "event-probe::probe.tick"),
                allow_grant("mcp:host", "event-probe::probe.tick"),
                allow_grant("event-test", "publish:event-probe::probe.tick"),
                allow_grant("mcp:host", "publish:event-probe::probe.tick"),
            ],
            timeline,
        )
    }

    #[test]
    fn view_subscription_uses_view_actor_for_broker_and_pane_for_delivery() {
        let timeline = timeline_with_stream();
        let mut grant = allow_grant("notes-app", "event-probe::probe.tick");
        grant.actor = Principal::plugin("notes-app", None).into();
        grant.workspace_root = Some(PathBuf::from("/workspace/notes"));
        let service = HostSubscriptionService::new_for_test([grant], Arc::clone(&timeline));
        let (reply, receiver) = std::sync::mpsc::sync_channel(1);
        let request = HostSubscribeRequest {
            publisher_plugin_id: "event-probe".to_string(),
            event_names: vec!["probe.tick".to_string()],
            payload_mode: PayloadMode::Full,
            trigger_mode: TriggerMode::Conversation,
            resource_id: None,
            from_pane_id: Some(41),
            subscriber_override: Some(plugin_subscriber_id(41)),
            principal: Principal::plugin_in_pane("notes-app", 41),
            workspace_root_override: Some(PathBuf::from("/workspace/notes")),
            subscriber_authority: SubscriberAuthority::External,
            context_id_override: Some(CTX),
            socket_caller: None,
            cancelled: None,
            reply,
        };

        assert!(service.classify_subscribe_request(request).is_none());
        let HostSubscribeReply::Ok {
            subscriber_type,
            subscriber_id,
            ..
        } = receiver.recv().unwrap()
        else {
            panic!("plugin subscription should be allowed");
        };
        assert_eq!(subscriber_type, ActorType::Plugin);
        assert_eq!(subscriber_id, "app-pane:41");
        let timeline = timeline.lock().unwrap();
        let subscription = &timeline.subscriptions()[0];
        assert_eq!(subscription.subscriber_type, ActorType::Plugin);
        assert_eq!(subscription.subscriber_id, "app-pane:41");
    }

    fn subscribe_request(
        event_names: Vec<String>,
        payload_mode: PayloadMode,
        override_id: Option<&str>,
    ) -> (
        HostSubscribeRequest,
        std::sync::mpsc::Receiver<HostSubscribeReply>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let req = HostSubscribeRequest {
            publisher_plugin_id: "event-probe".to_string(),
            event_names,
            payload_mode,
            trigger_mode: TriggerMode::Conversation,
            resource_id: None,
            from_pane_id: Some(7),
            subscriber_override: Some(override_id.unwrap_or("event-test").into()),
            principal: Principal::agent(override_id.unwrap_or("event-test")).unwrap(),
            workspace_root_override: Some(PathBuf::from("/tmp/ws")),
            subscriber_authority: SubscriberAuthority::External,
            context_id_override: Some(CTX),
            socket_caller: None,
            cancelled: None,
            reply: tx,
        };
        (req, rx)
    }

    /// A subscribe request that decouples the delivery routing key from the
    /// broker actor id (the host-MCP shape): grants are checked against
    /// `broker_actor`, deliveries route to the unique `delivery_id` (#2290).
    fn subscribe_request_decoupled(
        delivery_id: &str,
        broker_actor: &str,
    ) -> (
        HostSubscribeRequest,
        std::sync::mpsc::Receiver<HostSubscribeReply>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let req = HostSubscribeRequest {
            publisher_plugin_id: "event-probe".to_string(),
            event_names: vec!["probe.tick".to_string()],
            payload_mode: PayloadMode::Full,
            trigger_mode: TriggerMode::Conversation,
            resource_id: None,
            from_pane_id: None,
            subscriber_override: Some(delivery_id.to_string()),
            principal: Principal::agent(broker_actor).unwrap(),
            workspace_root_override: Some(PathBuf::from("/tmp/ws")),
            subscriber_authority: SubscriberAuthority::External,
            context_id_override: Some(CTX),
            socket_caller: None,
            cancelled: None,
            reply: tx,
        };
        (req, rx)
    }

    /// Two concurrent host-MCP waiters share the stable broker actor `mcp:host`
    /// but mint distinct delivery keys. Each must receive its own delivery, and
    /// tearing one down must leave the other live (#2290).
    #[test]
    fn concurrent_mcp_subscribers_do_not_collide() {
        let timeline = timeline_with_stream();
        let svc = granted_service(Arc::clone(&timeline));

        let (req_a, rx_a) = subscribe_request_decoupled("mcp:host:aaaa", "mcp:host");
        let (req_b, rx_b) = subscribe_request_decoupled("mcp:host:bbbb", "mcp:host");
        assert!(svc.classify_subscribe_request(req_a).is_none());
        assert!(svc.classify_subscribe_request(req_b).is_none());
        let (ta, sa) = match rx_a.recv().unwrap() {
            HostSubscribeReply::Ok {
                subscriber_type,
                subscriber_id,
                ..
            } => (subscriber_type, subscriber_id),
            HostSubscribeReply::Err { message } => panic!("subscribe A failed: {message}"),
        };
        let (tb, sb) = match rx_b.recv().unwrap() {
            HostSubscribeReply::Ok {
                subscriber_type,
                subscriber_id,
                ..
            } => (subscriber_type, subscriber_id),
            HostSubscribeReply::Err { message } => panic!("subscribe B failed: {message}"),
        };
        // The reply echoes the unique routing key, not the shared broker actor.
        assert_eq!(sa, "mcp:host:aaaa");
        assert_eq!(sb, "mcp:host:bbbb");
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), 2);

        // One emitted event fans out to both independent subscriptions.
        timeline
            .lock()
            .unwrap()
            .record_event(CTX, "event-probe", 7, probe_event(1))
            .expect("emit should record");

        // Tear down A. B's subscription and its queued delivery must survive.
        let (subs, _drops) = timeline.lock().unwrap().clear_subscriber(ta, &sa);
        assert_eq!(subs, 1, "clearing A removes exactly A's subscription");
        assert_eq!(
            timeline.lock().unwrap().subscriptions().len(),
            1,
            "B's subscription must remain after A is cleared"
        );
        let deliveries_b = timeline.lock().unwrap().take_deliveries_for(tb, &sb);
        assert_eq!(deliveries_b.len(), 1, "B still receives its own delivery");
        assert_eq!(deliveries_b[0].event, "probe.tick");
    }

    fn probe_event(count: u64) -> EmittedEvent {
        EmittedEvent {
            event: "probe.tick".to_string(),
            actor: PluginEventActor::User,
            actor_id: None,
            caused_by: None,
            summary: format!("Probe tick {count}"),
            resource_id: "probe-session".to_string(),
            resource_scope: Some("document".to_string()),
            revision_after: format!("tick-{count}"),
            payload: Some(serde_json::json!({ "count": count })),
            state_ref: None,
            revision_before: None,
            rollback_token: None,
            changed_resources: vec![],
            suggested_trigger: Some(TriggerMode::Conversation),
        }
    }

    /// `classify_subscribe_request` rejects a stream the plugin never declared,
    /// before the broker is consulted.
    #[test]
    fn handle_request_rejects_undeclared_stream() {
        let timeline = timeline_with_stream();
        let svc = granted_service(Arc::clone(&timeline));
        let (req, rx) = subscribe_request(vec!["nope.stream".to_string()], PayloadMode::Full, None);
        assert!(svc.classify_subscribe_request(req).is_none());
        match rx.recv().unwrap() {
            HostSubscribeReply::Err { message } => assert!(message.contains("not declared")),
            HostSubscribeReply::Ok { .. } => panic!("undeclared stream must be refused"),
        }
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
    }

    /// A CLI subscriber (no override) is identified by its pane.
    #[test]
    fn handle_request_uses_pane_identity() {
        let timeline = timeline_with_stream();
        let svc = granted_service(Arc::clone(&timeline));
        let (req, rx) = subscribe_request(vec!["probe.tick".to_string()], PayloadMode::Full, None);
        assert!(svc.classify_subscribe_request(req).is_none());
        match rx.recv().unwrap() {
            HostSubscribeReply::Ok { subscriber_id, .. } => assert_eq!(subscriber_id, "event-test"),
            HostSubscribeReply::Err { message } => panic!("should subscribe: {message}"),
        }
    }

    /// The MCP transport's host-stamped override identity is honoured.
    #[test]
    fn handle_request_honours_override_identity() {
        let timeline = timeline_with_stream();
        let svc = granted_service(Arc::clone(&timeline));
        let (req, rx) = subscribe_request(
            vec!["probe.tick".to_string()],
            PayloadMode::Full,
            Some("mcp:host"),
        );
        assert!(svc.classify_subscribe_request(req).is_none());
        match rx.recv().unwrap() {
            HostSubscribeReply::Ok { subscriber_id, .. } => assert_eq!(subscriber_id, "mcp:host"),
            HostSubscribeReply::Err { message } => panic!("should subscribe: {message}"),
        }
    }

    /// Default `Ask` posture parks a consent instead of recording or erroring.
    /// `AllowOnce` then records the subscription and replies `Ok` with the
    /// host-stamped identity — no grant is persisted.
    #[test]
    fn consent_allow_once_records_session_subscription() {
        let timeline = timeline_with_stream();
        // No grant + no posture → broker default Ask.
        let mut svc = HostSubscriptionService::new_for_test([], Arc::clone(&timeline));
        let (req, rx) = subscribe_request(vec!["probe.tick".to_string()], PayloadMode::Full, None);
        let consent = svc
            .classify_subscribe_request(req)
            .expect("Ask must park a consent, not answer inline");
        assert_eq!(consent.subscriber_id, "event-test");
        assert!(timeline.lock().unwrap().subscriptions().is_empty());

        svc.resolve_consent(consent, ConsentChoice::AllowOnce);
        match rx.recv().unwrap() {
            HostSubscribeReply::Ok { subscriber_id, .. } => assert_eq!(subscriber_id, "event-test"),
            HostSubscribeReply::Err { message } => panic!("allow-once should subscribe: {message}"),
        }
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);
    }

    /// `Deny` answers the transport with a permission error and records nothing.
    #[test]
    fn consent_deny_refuses_and_records_nothing() {
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new_for_test([], Arc::clone(&timeline));
        let (req, rx) = subscribe_request(vec!["probe.tick".to_string()], PayloadMode::Full, None);
        let consent = svc
            .classify_subscribe_request(req)
            .expect("Ask must park a consent");
        svc.resolve_consent(consent, ConsentChoice::Deny);
        match rx.recv().unwrap() {
            HostSubscribeReply::Err { message } => assert!(message.contains("denied by user")),
            HostSubscribeReply::Ok { .. } => panic!("deny must refuse"),
        }
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
    }

    /// `AllowAlways` persists an `Allow` grant: a fresh service over the same
    /// profile dir subscribes without prompting (classify answers inline).
    #[test]
    fn consent_allow_always_persists_grant() {
        let dir = tempfile::tempdir().unwrap();
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let (req, rx) = subscribe_request(vec!["probe.tick".to_string()], PayloadMode::Full, None);
        let consent = svc
            .classify_subscribe_request(req)
            .expect("Ask must park a consent");
        use crate::broker::ask::Lifetime;
        assert_eq!(consent.ask().lifetimes, [Lifetime::Once, Lifetime::Standing]);
        svc.resolve_consent(consent, ConsentChoice::AllowAlways);
        assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Ok { .. }));

        // Fresh service over the same profile dir: the persisted grant makes the
        // next subscribe pass inline (no parked consent).
        let svc2 = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let (req2, rx2) =
            subscribe_request(vec!["probe.tick".to_string()], PayloadMode::Full, None);
        assert!(
            svc2.classify_subscribe_request(req2).is_none(),
            "persisted ALWAYS grant must answer inline, not re-prompt"
        );
        assert!(matches!(rx2.recv().unwrap(), HostSubscribeReply::Ok { .. }));
    }

    #[test]
    fn pane_disk_event_subscribe_repeats_and_is_revocable_in_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let admitted = pane_scope(7, &[]);
        let principal = Principal::Pane(admitted.authority.principal());
        let request = || {
            let (mut req, rx) =
                subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
            req.principal = principal.clone();
            req.subscriber_authority = SubscriberAuthority::Pane(admitted.clone());
            (req, rx)
        };
        let (req, rx) = request();
        let consent = svc.classify_subscribe_request(req).unwrap();
        svc.resolve_consent(consent, ConsentChoice::AllowAlways);
        assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Err { .. }));
        assert!(svc.monitor().records_for(&principal).entries().is_empty());

        let (req, rx) = request();
        let consent = svc.classify_subscribe_request(req).unwrap();
        svc.resolve_consent(consent, ConsentChoice::AllowPane);
        assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Ok { .. }));
        emit(&timeline, "probe.tick");
        assert_eq!(delivered(&timeline), vec!["probe.tick"]);
        let (mut req, rx) = request();
        req.subscriber_override = Some("second-registration".into());
        assert!(svc.classify_subscribe_request(req).is_none());
        assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Ok { .. }));

        let entries = svc.monitor().records_for(&principal).entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].duration, "pane");
        svc.monitor().seed_grants_for_test(
            [crate::broker::plugin_disk_control(dir.path())],
            crate::broker::gate::TestGrantSeed::Seal,
        );
        crate::broker::assert_plugin_only_on_disk(dir.path());

        emit(&timeline, "probe.tick");
        let caller = crate::broker::gate::PermissionCaller {
            owner: crate::broker::principal::RecordOwner::Host("desktop".into()),
            revoke_scope: crate::broker::gate::RevokeScope::Any,
        };
        assert!(matches!(
            svc.monitor()
                .mutate_entry(&entries[0].id, "revoke", &caller),
            crate::broker::gate::PermissionMutation::Applied { .. },
        ));
        assert!(delivered(&timeline).is_empty(), "queued delivery withheld");
        emit(&timeline, "probe.tick");
        assert!(delivered(&timeline).is_empty(), "future delivery withheld");
        assert!(timeline
            .lock()
            .unwrap()
            .take_deliveries_for(ActorType::Pane, "second-registration",)
            .is_empty());
        assert!(svc.classify_subscribe_request(request().0).is_some());
    }

    #[test]
    fn pane_disk_host_created_lifecycle_grant_stays_live_after_plugin_mint() {
        use crate::broker::principal::PluginInstance;
        let dir = tempfile::tempdir().unwrap();
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new(dir.path(), timeline);
        let admitted = pane_scope(7, &[]);
        let pane = admitted.authority.principal();
        let workspace = Path::new("/tmp/ws");
        let child = 8;
        svc.allow_parent_child_lifecycle(&pane, child, workspace);

        let principal = Principal::Pane(pane);
        let can_subscribe = || {
            admit_stream_members_for_resource(
                svc.monitor(),
                None,
                Some(workspace),
                crate::host::pane_lifecycle::PUBLISHER,
                &principal,
                ActorScope::User,
                Some(svc.monitor().session_id()),
                &[crate::host::pane_lifecycle::STREAM.to_owned()],
                Some(&child.to_string()),
                false,
            )
            .is_ok()
        };
        assert!(can_subscribe());
        svc.monitor().materialize_wasm_sets(
            &PluginInstance::new("durability-probe", None),
            "",
            workspace,
            &["probe".to_string()].into(),
        );
        crate::broker::assert_plugin_only_on_disk(dir.path());
        assert!(can_subscribe());
    }

    /// Stint 1497 with one grant store: a seal-key rotation resets grants.
    /// The service reads the monitor's store, so after the reset the open
    /// subscription delivers nothing and the next subscribe asks again,
    /// both when the store is reloaded in place (the Keychain-prompt
    /// recovery) and when the host starts again on the reset profile.
    #[test]
    fn a_seal_reset_drops_subscription_grants_and_asks_again() {
        let dir = tempfile::tempdir().unwrap();
        crate::broker::gate::PermissionMonitor::reload_for_test(dir.path());
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let admitted = pane_scope(7, &[]);
        let (mut req, rx) = subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
        req.principal = Principal::Pane(admitted.authority.principal());
        req.subscriber_authority = SubscriberAuthority::Pane(admitted.clone());
        let consent = svc.classify_subscribe_request(req).expect("asks first");
        svc.resolve_consent(consent, ConsentChoice::AllowPane);
        assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Ok { .. }));
        emit(&timeline, "probe.tick");

        svc.monitor().reset_grants_for_test().unwrap();
        assert!(
            svc.monitor()
                .records_for(&Principal::Pane(admitted.authority.principal()),)
                .entries()
                .is_empty(),
            "grants were reset"
        );
        assert_eq!(delivered(&timeline), Vec::<String>::new(), "dropped");
        let (mut req, _rx) = subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
        req.principal = Principal::Pane(admitted.authority.principal());
        req.subscriber_authority = SubscriberAuthority::Pane(admitted.clone());
        assert!(svc.classify_subscribe_request(req).is_some(), "asks again");

        // A host start on the reset profile opens the same one store.
        crate::broker::gate::PermissionMonitor::reload_for_test(dir.path());
        let svc2 = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let (mut req, _rx) = subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
        req.principal = Principal::Pane(admitted.authority.principal());
        req.subscriber_authority = SubscriberAuthority::Pane(admitted);
        assert!(
            svc2.classify_subscribe_request(req).is_some(),
            "asks after restart"
        );
    }

    /// End-to-end: subscribe (full payload) → emit → the delivery carries the
    /// structured payload, then disconnect cleanup drops the subscription and
    /// any queued deliveries.
    #[test]
    fn delivery_full_payload_then_disconnect_cleanup() {
        let timeline = timeline_with_stream();
        let svc = granted_service(Arc::clone(&timeline));
        let (req, rx) = subscribe_request(vec!["probe.tick".to_string()], PayloadMode::Full, None);
        assert!(svc.classify_subscribe_request(req).is_none());
        let (stype, sid) = match rx.recv().unwrap() {
            HostSubscribeReply::Ok {
                subscriber_type,
                subscriber_id,
                ..
            } => (subscriber_type, subscriber_id),
            HostSubscribeReply::Err { message } => panic!("subscribe failed: {message}"),
        };

        timeline
            .lock()
            .unwrap()
            .record_event(CTX, "event-probe", 7, probe_event(3))
            .expect("emit should record");

        let deliveries = timeline.lock().unwrap().take_deliveries_for(stype, &sid);
        assert_eq!(deliveries.len(), 1);
        let d = &deliveries[0];
        assert_eq!(d.event, "probe.tick");
        assert_eq!(d.summary.as_deref(), Some("Probe tick 3"));
        assert_eq!(d.payload, Some(serde_json::json!({ "count": 3 })));

        // Disconnect: a second event re-queues, then clear_subscriber wipes it.
        timeline
            .lock()
            .unwrap()
            .record_event(CTX, "event-probe", 7, probe_event(4))
            .expect("emit should record");
        assert_eq!(timeline.lock().unwrap().pending_delivery_count(), 1);
        let (subs, drops) = timeline.lock().unwrap().clear_subscriber(stype, &sid);
        assert_eq!(subs, 1);
        assert_eq!(drops, 1);
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
    }

    /// `PayloadMode::Summary` delivers the summary but withholds the payload.
    #[test]
    fn delivery_summary_mode_withholds_payload() {
        let timeline = timeline_with_stream();
        let svc = granted_service(Arc::clone(&timeline));
        let (req, rx) =
            subscribe_request(vec!["probe.tick".to_string()], PayloadMode::Summary, None);
        assert!(svc.classify_subscribe_request(req).is_none());
        let (stype, sid) = match rx.recv().unwrap() {
            HostSubscribeReply::Ok {
                subscriber_type,
                subscriber_id,
                ..
            } => (subscriber_type, subscriber_id),
            HostSubscribeReply::Err { message } => panic!("subscribe failed: {message}"),
        };
        timeline
            .lock()
            .unwrap()
            .record_event(CTX, "event-probe", 7, probe_event(1))
            .expect("emit should record");
        let deliveries = timeline.lock().unwrap().take_deliveries_for(stype, &sid);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].summary.as_deref(), Some("Probe tick 1"));
        assert_eq!(deliveries[0].payload, None);
    }

    // ── Publish (declare + emit) ────────────────────────────────────────────

    fn publish_request(
        plugin_id: &str,
        action: PublishAction,
        override_id: Option<&str>,
    ) -> (
        HostPublishRequest,
        std::sync::mpsc::Receiver<HostPublishReply>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let req = HostPublishRequest {
            connection: None,
            plugin_id: plugin_id.to_string(),
            action,
            from_pane_id: Some(7),
            subscriber_override: Some(override_id.unwrap_or("event-test").into()),
            workspace_root_override: Some(PathBuf::from("/tmp/ws")),
            context_id_override: Some(CTX),
            socket_caller: None,
            reply: tx,
        };
        (req, rx)
    }

    #[test]
    fn pane_disk_event_publish_is_scoped_to_the_approved_target() {
        use crate::broker::caller::{PaneCaller, PeerWitness, SocketCaller};
        let dir = tempfile::tempdir().unwrap();
        let timeline = timeline_with_stream();
        declare(&timeline, "probe.late");
        let mut svc = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let admitted = pane_scope(7, &[]);
        let caller = SocketCaller::Pane(PaneCaller {
            terminal_pane: 7,
            visible_pane: 7,
            context_id: CTX,
            window_id: 1,
            peer: PeerWitness::capture(std::process::id()),
            authority: Arc::clone(&admitted.authority),
            scope_revision: admitted.revision,
        });
        let request = |name: &str| {
            let mut event = probe_event(3);
            event.event = name.to_string();
            let (mut req, rx) =
                publish_request("event-probe", PublishAction::Emit(Box::new(event)), None);
            req.socket_caller = Some(caller.clone());
            (req, rx)
        };
        let (req, rx) = request("probe.tick");
        let consent = svc.classify_publish_request(req).unwrap();
        svc.resolve_consent(consent, ConsentChoice::AllowAlways);
        assert!(matches!(rx.recv().unwrap(), HostPublishReply::Err { .. }));
        assert!(timeline.lock().unwrap().events().is_empty());

        let (req, rx) = request("probe.tick");
        let consent = svc.classify_publish_request(req).unwrap();
        svc.resolve_consent(consent, ConsentChoice::AllowPane);
        assert!(matches!(rx.recv().unwrap(), HostPublishReply::Ok { .. }));
        let (req, rx) = request("probe.tick");
        assert!(svc.classify_publish_request(req).is_none());
        assert!(matches!(rx.recv().unwrap(), HostPublishReply::Ok { .. }));
        assert!(svc
            .classify_publish_request(request("probe.late").0)
            .is_some());
        let (mut subscribe, _rx) =
            subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
        subscribe.principal = caller.principal().unwrap();
        subscribe.subscriber_authority = SubscriberAuthority::Pane(admitted);
        assert!(svc.classify_subscribe_request(subscribe).is_some());
        svc.monitor().seed_grants_for_test(
            [crate::broker::plugin_disk_control(dir.path())],
            crate::broker::gate::TestGrantSeed::Seal,
        );
        crate::broker::assert_plugin_only_on_disk(dir.path());
    }

    fn pane_caller(
        admitted: &crate::host::plugin_timeline::AdmittedScope,
    ) -> crate::broker::caller::SocketCaller {
        use crate::broker::caller::{PaneCaller, PeerWitness, SocketCaller};
        SocketCaller::Pane(PaneCaller {
            terminal_pane: 7,
            visible_pane: 7,
            context_id: CTX,
            window_id: 1,
            peer: PeerWitness::capture(std::process::id()),
            authority: Arc::clone(&admitted.authority),
            scope_revision: admitted.revision,
        })
    }

    fn pane_emit(
        caller: &crate::broker::caller::SocketCaller,
    ) -> (
        HostPublishRequest,
        std::sync::mpsc::Receiver<HostPublishReply>,
    ) {
        let (mut req, rx) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(1))),
            None,
        );
        req.socket_caller = Some(caller.clone());
        (req, rx)
    }

    /// Stint 1238 slice 6: a pane that moved after its socket request was
    /// admitted publishes nothing, as its subscribe would not.
    #[test]
    fn publish_from_a_pane_moved_since_admission_is_refused() {
        let timeline = timeline_with_stream();
        let admitted = pane_scope(7, &[]);
        let svc = HostSubscriptionService::new_for_test(
            [allow_pane(&admitted, "publish:event-probe::probe.tick")],
            Arc::clone(&timeline),
        );
        let caller = pane_caller(&admitted);
        admitted
            .authority
            .publish_move(CTX, PathBuf::from("/tmp/ws"));

        let (req, rx) = pane_emit(&caller);
        assert!(svc.classify_publish_request(req).is_none());
        assert!(matches!(rx.recv().unwrap(), HostPublishReply::Err { .. }));
        assert!(timeline.lock().unwrap().events().is_empty());
    }

    /// Stint 1238 slice 6: the pane's own ceiling bounds its publish, as it
    /// bounds its subscribe.
    #[test]
    fn publish_under_a_pane_ceiling_deny_is_refused() {
        let timeline = timeline_with_stream();
        let admitted = pane_scope(7, &["publish:event-probe::probe.tick"]);
        let svc = HostSubscriptionService::new_for_test(
            [allow_pane(&admitted, "publish:event-probe::probe.tick")],
            Arc::clone(&timeline),
        );
        let (req, rx) = pane_emit(&pane_caller(&admitted));
        assert!(svc.classify_publish_request(req).is_none());
        assert!(matches!(
            rx.recv().unwrap(),
            HostPublishReply::Err { message } if message == "blocked by broker: deny"
        ));
        assert!(timeline.lock().unwrap().events().is_empty());
    }

    /// Stint 1238 slice 6: a once grant admits one publish; the next asks.
    #[test]
    fn a_once_publish_grant_admits_exactly_one_emit() {
        let timeline = timeline_with_stream();
        let mut once = allow_grant("event-test", "publish:event-probe::probe.tick");
        once.duration = GrantDuration::Once;
        let svc = HostSubscriptionService::new_for_test([once], Arc::clone(&timeline));
        let emit = || {
            publish_request(
                "event-probe",
                PublishAction::Emit(Box::new(probe_event(1))),
                None,
            )
        };
        let (req, rx) = emit();
        assert!(svc.classify_publish_request(req).is_none());
        assert!(matches!(rx.recv().unwrap(), HostPublishReply::Ok { .. }));
        assert!(
            svc.classify_publish_request(emit().0).is_some(),
            "the spent once grant must not admit a second emit"
        );
        assert_eq!(timeline.lock().unwrap().events().len(), 1);
    }

    /// A granted emit records the event and host-stamps the emitter identity
    /// (`pane:7`) — never letting `actor_id` default to the plugin-id namespace.
    #[test]
    fn publish_emit_records_and_host_stamps_actor() {
        let timeline = timeline_with_stream();
        let svc = granted_service(Arc::clone(&timeline));
        let (req, rx) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(3))),
            None,
        );
        assert!(svc.classify_publish_request(req).is_none());
        match rx.recv().unwrap() {
            HostPublishReply::Ok { event_id, .. } => assert_eq!(event_id, Some(1)),
            HostPublishReply::Err { message } => panic!("emit should record: {message}"),
        }
        let t = timeline.lock().unwrap();
        assert_eq!(t.events().len(), 1);
        assert_eq!(t.events()[0].actor_id, "event-test");
    }

    /// The host-stamped override identity (MCP) is honoured for publish too.
    #[test]
    fn publish_honours_override_identity() {
        let timeline = timeline_with_stream();
        let svc = granted_service(Arc::clone(&timeline));
        let (req, rx) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(5))),
            Some("mcp:host"),
        );
        assert!(svc.classify_publish_request(req).is_none());
        assert!(matches!(rx.recv().unwrap(), HostPublishReply::Ok { .. }));
        assert_eq!(timeline.lock().unwrap().events()[0].actor_id, "mcp:host");
    }

    /// Emitting on a stream the plugin never declared is refused before the broker,
    /// with a precise error and nothing recorded.
    #[test]
    fn publish_emit_rejects_undeclared_stream() {
        let timeline = timeline_with_stream();
        let svc = granted_service(Arc::clone(&timeline));
        let mut ev = probe_event(1);
        ev.event = "nope.stream".to_string();
        let (req, rx) = publish_request("event-probe", PublishAction::Emit(Box::new(ev)), None);
        assert!(svc.classify_publish_request(req).is_none());
        match rx.recv().unwrap() {
            HostPublishReply::Err { message } => assert!(message.contains("not declared")),
            HostPublishReply::Ok { .. } => panic!("undeclared emit must be refused"),
        }
        assert!(timeline.lock().unwrap().events().is_empty());
    }

    /// Default `Ask` parks a publish consent (verb "publish to") instead of
    /// declaring; `AllowOnce` then declares the stream.
    #[test]
    fn publish_declare_ask_then_allow_once_declares() {
        let timeline = Arc::new(Mutex::new(PluginTimeline::default()));
        let mut svc = HostSubscriptionService::new_for_test([], Arc::clone(&timeline));
        let decls = vec![EventStreamDecl {
            name: "foo.stream".to_string(),
            schema: serde_json::json!({"type": "object"}),
            description: None,
        }];
        let (req, rx) = publish_request("declare-probe", PublishAction::Declare(decls), None);
        let consent = svc
            .classify_publish_request(req)
            .expect("Ask must park a consent");
        assert_eq!(consent.subscriber_id, "event-test");
        assert_eq!(consent.action_verb(), "publish to");
        assert!(timeline
            .lock()
            .unwrap()
            .declared_streams(CTX, "declare-probe")
            .is_empty());

        svc.resolve_consent(consent, ConsentChoice::AllowOnce);
        match rx.recv().unwrap() {
            HostPublishReply::Ok { detail, .. } => assert!(detail.contains("foo.stream")),
            HostPublishReply::Err { message } => panic!("allow-once should declare: {message}"),
        }
        assert_eq!(
            timeline
                .lock()
                .unwrap()
                .declared_streams(CTX, "declare-probe")
                .len(),
            1
        );
    }

    /// `Deny` answers the transport with a permission error and records nothing.
    #[test]
    fn publish_deny_refuses_and_records_nothing() {
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new_for_test([], Arc::clone(&timeline));
        let (req, rx) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(1))),
            None,
        );
        let consent = svc
            .classify_publish_request(req)
            .expect("Ask must park a consent");
        svc.resolve_consent(consent, ConsentChoice::Deny);
        match rx.recv().unwrap() {
            HostPublishReply::Err { message } => assert!(message.contains("denied by user")),
            HostPublishReply::Ok { .. } => panic!("deny must refuse"),
        }
        assert!(timeline.lock().unwrap().events().is_empty());
    }

    /// `AllowAlways` persists an `Allow` grant: a fresh service over the same
    /// profile dir emits without prompting (classify answers inline).
    #[test]
    fn publish_allow_always_persists_grant() {
        let dir = tempfile::tempdir().unwrap();
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let (req, rx) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(1))),
            None,
        );
        let consent = svc
            .classify_publish_request(req)
            .expect("Ask must park a consent");
        svc.resolve_consent(consent, ConsentChoice::AllowAlways);
        assert!(matches!(rx.recv().unwrap(), HostPublishReply::Ok { .. }));

        let svc2 = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let (req2, rx2) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(2))),
            None,
        );
        assert!(
            svc2.classify_publish_request(req2).is_none(),
            "persisted ALWAYS grant must publish inline, not re-prompt"
        );
        assert!(matches!(rx2.recv().unwrap(), HostPublishReply::Ok { .. }));
        assert_eq!(timeline.lock().unwrap().events().len(), 2);
    }

    /// A persisted subscribe (read) `AllowAlways` grant must NOT authorize a
    /// publish: the emit path still parks a consent (broker `Ask`), because read
    /// and write use distinct grant targets.
    #[test]
    fn subscribe_grant_does_not_authorize_publish() {
        let dir = tempfile::tempdir().unwrap();
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));

        // Grant a persistent subscribe (read) Allow-Always.
        let (sub_req, sub_rx) =
            subscribe_request(vec!["probe.tick".to_string()], PayloadMode::Full, None);
        let consent = svc
            .classify_subscribe_request(sub_req)
            .expect("Ask must park a subscribe consent");
        svc.resolve_consent(consent, ConsentChoice::AllowAlways);
        assert!(matches!(
            sub_rx.recv().unwrap(),
            HostSubscribeReply::Ok { .. }
        ));

        // A publish from the same identity must still be gated (Ask → parked),
        // not silently authorized by the read grant.
        let svc2 = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let (pub_req, _pub_rx) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(1))),
            None,
        );
        assert!(
            svc2.classify_publish_request(pub_req).is_some(),
            "a read grant must not authorize a publish"
        );
    }

    /// A persisted publish (write) `AllowAlways` grant must NOT authorize a
    /// subscribe: the subscribe path still parks a consent (broker `Ask`).
    #[test]
    fn publish_grant_does_not_authorize_subscribe() {
        let dir = tempfile::tempdir().unwrap();
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));

        // Grant a persistent publish (write) Allow-Always.
        let (pub_req, pub_rx) = publish_request(
            "event-probe",
            PublishAction::Emit(Box::new(probe_event(1))),
            None,
        );
        let consent = svc
            .classify_publish_request(pub_req)
            .expect("Ask must park a publish consent");
        svc.resolve_consent(consent, ConsentChoice::AllowAlways);
        assert!(matches!(
            pub_rx.recv().unwrap(),
            HostPublishReply::Ok { .. }
        ));

        // A subscribe from the same identity must still be gated (Ask → parked).
        let svc2 = HostSubscriptionService::new(dir.path(), Arc::clone(&timeline));
        let (sub_req, _sub_rx) =
            subscribe_request(vec!["probe.tick".to_string()], PayloadMode::Full, None);
        assert!(
            svc2.classify_subscribe_request(sub_req).is_some(),
            "a write grant must not authorize a subscribe"
        );
    }

    /// A pane incarnation under `deny` (exact stream targets).
    fn pane_scope(pane_id: u64, deny: &[&str]) -> crate::host::plugin_timeline::AdmittedScope {
        let live = crate::broker::pane_authority::LivePaneAuthority::admitted(
            crate::broker::pane_authority::PaneAuthority::for_test(
                pane_id,
                crate::broker::pane_authority::Ceiling::Posture {
                    posture: PermissionPosture {
                        default_posture: Decision::Ask,
                        allow: Vec::new(),
                        ask: Vec::new(),
                        deny: deny.iter().map(|d| d.to_string()).collect(),
                    },
                },
                CTX,
                PathBuf::from("/tmp/ws"),
            ),
        );
        live.mark_live();
        crate::host::plugin_timeline::AdmittedScope::of(&live)
    }

    fn declare(timeline: &Arc<Mutex<PluginTimeline>>, name: &str) {
        timeline
            .lock()
            .unwrap()
            .declare_streams(
                CTX,
                "event-probe",
                vec![EventStreamDecl {
                    name: name.to_string(),
                    schema: serde_json::json!({"type": "object"}),
                    description: None,
                }],
            )
            .unwrap();
    }

    fn emit(timeline: &Arc<Mutex<PluginTimeline>>, name: &str) {
        let mut event = probe_event(1);
        event.event = name.to_string();
        timeline
            .lock()
            .unwrap()
            .record_event(CTX, "event-probe", 7, event)
            .expect("emit records");
    }

    fn delivered(timeline: &Arc<Mutex<PluginTimeline>>) -> Vec<String> {
        timeline
            .lock()
            .unwrap()
            .take_deliveries_for(ActorType::Pane, "event-test")
            .into_iter()
            .map(|d| d.event)
            .collect()
    }

    /// Stint 1716 (design-3306 widening): two subscribers of one app share
    /// its broker identity. Approving Always A+B for the second re-records
    /// A's row; the first keeps receiving its queued and later A, never B.
    /// Revoking B narrows the second back to A.
    #[test]
    fn widening_or_re_recording_an_always_grant_keeps_the_live_subscription() {
        let timeline = timeline_with_stream();
        declare(&timeline, "probe.late");
        let mut svc = HostSubscriptionService::new_for_test([], Arc::clone(&timeline));
        let mut subscribe = |delivery: &str, events: &[&str]| {
            let (mut req, rx) = subscribe_request_decoupled(delivery, "app-probe");
            req.event_names = events.iter().map(|e| e.to_string()).collect();
            req.subscriber_authority = SubscriberAuthority::Plugin;
            if let Some(consent) = svc.classify_subscribe_request(req) {
                svc.resolve_consent(consent, ConsentChoice::AllowAlways);
            }
            assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Ok { .. }));
        };
        let take = |id: &str| -> Vec<String> {
            let mut t = timeline.lock().unwrap();
            let got = t.take_deliveries_for(ActorType::Agent, id);
            got.into_iter().map(|d| d.event).collect()
        };
        subscribe("pane-1", &["probe.tick"]);
        emit(&timeline, "probe.tick");
        subscribe("pane-2", &["probe.tick", "probe.late"]);
        emit(&timeline, "probe.late");
        emit(&timeline, "probe.tick");
        assert_eq!(
            take("pane-1"),
            ["probe.tick", "probe.tick"],
            "A only, queued and later"
        );
        assert_eq!(take("pane-2"), ["probe.late", "probe.tick"]);

        let late: Vec<String> = svc
            .monitor()
            .grant_store()
            .records()
            .iter()
            .filter(|r| r.target_id == "event-probe::probe.late")
            .map(|r| r.grant_id.clone())
            .collect();
        assert_eq!(late.len(), 1);
        assert!(svc.monitor().revoke_grant_id(&late[0]).unwrap());
        emit(&timeline, "probe.late");
        emit(&timeline, "probe.tick");
        assert_eq!(take("pane-2"), ["probe.tick"], "narrowed to A");
        assert_eq!(take("pane-1"), ["probe.tick"]);
    }

    /// Stint 1716 (round 3): with Always A on file, Allow Once for A+B
    /// creates and claims a once grant only for B. Nothing is left for A, so
    /// after Always A is revoked an A-only subscription asks again.
    #[test]
    fn a_once_consent_leaves_no_unclaimed_grant_behind() {
        let timeline = timeline_with_stream();
        declare(&timeline, "probe.late");
        let admitted = pane_scope(7, &[]);
        let always = allow_pane(&admitted, "event-probe::probe.tick");
        let always_id = always.grant_id.clone();
        let mut svc = HostSubscriptionService::new_for_test([always], Arc::clone(&timeline));
        let subscribe = |svc: &mut HostSubscriptionService, events: &[&str]| {
            let names = events.iter().map(|e| e.to_string()).collect();
            let (mut req, rx) = subscribe_request(names, PayloadMode::Full, None);
            req.principal = Principal::Pane(admitted.authority.principal());
            req.subscriber_authority = SubscriberAuthority::Pane(admitted.clone());
            (svc.classify_subscribe_request(req), rx)
        };
        let (consent, rx) = subscribe(&mut svc, &["probe.tick", "probe.late"]);
        svc.resolve_consent(consent.expect("B asks"), ConsentChoice::AllowOnce);
        assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Ok { .. }));
        assert!(svc.monitor().revoke_grant_id(&always_id).unwrap());
        assert!(
            subscribe(&mut svc, &["probe.tick"]).0.is_some(),
            "an A-only subscription asks; no leftover once grant admits it"
        );
    }

    /// Stint 1716 (design-3306 once): a once consent authorizes one
    /// registration, which delivers every event while it lives; a second
    /// registration asks again.
    #[test]
    fn a_once_consent_is_one_registration() {
        let timeline = timeline_with_stream();
        let mut svc = HostSubscriptionService::new_for_test([], Arc::clone(&timeline));
        let subscribe = |svc: &mut HostSubscriptionService| {
            let (mut req, rx) =
                subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
            let admitted = pane_scope(7, &[]);
            req.principal = Principal::Pane(admitted.authority.principal());
            req.subscriber_authority = SubscriberAuthority::Pane(admitted);
            (svc.classify_subscribe_request(req), rx)
        };
        let (consent, rx) = subscribe(&mut svc);
        svc.resolve_consent(consent.expect("asks first"), ConsentChoice::AllowOnce);
        assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Ok { .. }));
        emit(&timeline, "probe.tick");
        emit(&timeline, "probe.tick");
        assert_eq!(delivered(&timeline), ["probe.tick", "probe.tick"]);
        assert!(
            subscribe(&mut svc).0.is_some(),
            "a second registration asks"
        );
    }

    /// Stint 1716: an event queued while the subscription was admitted is not
    /// handed over once the pane's scope moves, the pane closes, or the grant
    /// that allowed it is revoked. The drain itself checks the delivery
    /// permit, not only routing.
    #[test]
    fn queued_deliveries_are_withheld_after_scope_change_revoke_or_grant_revocation() {
        for change in ["none", "scope", "close", "grant"] {
            let timeline = timeline_with_stream();
            let admitted = pane_scope(7, &[]);
            let grant = allow_pane(&admitted, "event-probe::probe.tick");
            let grant_id = grant.grant_id.clone();
            let service = HostSubscriptionService::new_for_test([grant], Arc::clone(&timeline));
            let (mut req, rx) =
                subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
            req.principal = Principal::Pane(admitted.authority.principal());
            req.subscriber_authority = SubscriberAuthority::Pane(admitted.clone());
            assert!(service.classify_subscribe_request(req).is_none());
            assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Ok { .. }));
            emit(&timeline, "probe.tick");
            assert_eq!(
                timeline.lock().unwrap().pending_delivery_count(),
                1,
                "queued"
            );
            let revision = admitted.authority.scope().revision;
            match change {
                "scope" => {
                    admitted
                        .authority
                        .publish_scope(PathBuf::from("/tmp/elsewhere"));
                }
                "close" => admitted.authority.revoke(),
                "grant" => assert!(service.monitor().revoke_grant_id(&grant_id).unwrap()),
                _ => {}
            }
            if change == "none" {
                assert_eq!(delivered(&timeline), vec!["probe.tick"], "positive control");
                continue;
            }
            if change == "grant" {
                assert!(!admitted.authority.is_revoked());
                assert_eq!(admitted.authority.scope().revision, revision);
            }
            assert_eq!(
                delivered(&timeline),
                Vec::<String>::new(),
                "old-scope data is not delivered ({change})"
            );
        }
    }

    /// Round 3 item 4, round 4 aggregate: "all streams" from a pane is
    /// authorized member by member under its grant, with exact allow grants
    /// on file for every member. One denied member refuses the whole request
    /// and nothing is delivered. Allowed members are delivered; a member
    /// declared later is not; and nothing is delivered once the pane's scope
    /// revision moves. Consent given after a scope change releases nothing.
    #[test]
    fn pane_all_streams_subscription_is_member_exact_and_scope_bound() {
        let timeline = timeline_with_stream();
        declare(&timeline, "probe.secret");
        let admitted = pane_scope(7, &[]);
        let restricted = pane_scope(7, &["event-probe::probe.secret"]);
        let grants = [&admitted, &restricted].into_iter().flat_map(|scope| {
            ["probe.tick", "probe.secret", "probe.late", "*"]
                .map(|stream| allow_pane(scope, &format!("event-probe::{stream}")))
        });
        let service = HostSubscriptionService::new_for_test(grants, Arc::clone(&timeline));

        let (mut req, rx) = subscribe_request(Vec::new(), PayloadMode::Full, None);
        req.principal = Principal::Pane(restricted.authority.principal());
        req.subscriber_authority = SubscriberAuthority::Pane(restricted);
        assert!(service.classify_subscribe_request(req).is_none());
        assert!(
            matches!(rx.recv().unwrap(), HostSubscribeReply::Err { .. }),
            "a denied member refuses the aggregate"
        );
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
        emit(&timeline, "probe.secret");
        emit(&timeline, "probe.tick");
        assert_eq!(
            delivered(&timeline),
            Vec::<String>::new(),
            "zero deliveries"
        );

        // Positive control: every member allowed.
        let (mut req, rx) = subscribe_request(Vec::new(), PayloadMode::Full, None);
        req.principal = Principal::Pane(admitted.authority.principal());
        req.subscriber_authority = SubscriberAuthority::Pane(admitted.clone());
        assert!(service.classify_subscribe_request(req).is_none());
        assert!(matches!(rx.recv().unwrap(), HostSubscribeReply::Ok { .. }));
        emit(&timeline, "probe.secret");
        emit(&timeline, "probe.tick");
        assert_eq!(delivered(&timeline), vec!["probe.secret", "probe.tick"]);
        declare(&timeline, "probe.late");
        emit(&timeline, "probe.late");
        assert_eq!(
            delivered(&timeline),
            Vec::<String>::new(),
            "a member declared later is not delivered"
        );
        admitted
            .authority
            .publish_scope(PathBuf::from("/tmp/elsewhere"));
        emit(&timeline, "probe.tick");
        assert_eq!(
            delivered(&timeline),
            Vec::<String>::new(),
            "nothing is delivered after the scope revision moves"
        );

        // Delayed consent: admitted in one scope, answered in another.
        let mut service = HostSubscriptionService::new_for_test([], Arc::clone(&timeline));
        let admitted = pane_scope(7, &[]);
        let (mut req, rx) = subscribe_request(vec!["probe.tick".into()], PayloadMode::Full, None);
        req.principal = Principal::Pane(admitted.authority.principal());
        req.subscriber_authority = SubscriberAuthority::Pane(admitted.clone());
        let consent = service
            .classify_subscribe_request(req)
            .expect("no grant: consent is asked");
        let before = timeline.lock().unwrap().subscriptions().len();
        admitted
            .authority
            .publish_scope(PathBuf::from("/tmp/elsewhere"));
        service.resolve_consent(consent, ConsentChoice::AllowOnce);
        assert!(
            matches!(rx.recv().unwrap(), HostSubscribeReply::Err { .. }),
            "consent cannot release an effect in another scope"
        );
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), before);
    }
}
