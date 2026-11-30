//! App event timeline.
//!
//! Plugins own state. The host owns the timeline. Agents never own plugin state.
//!
//! This module is the host-owned record of:
//! - **Declared event streams**: plugins must declare named streams (with a
//!   schema) before emitting on them.
//! - **App events**: every accepted `HostRequest::EmitEvent` enters the
//!   timeline. Malformed events are rejected and logged, never recorded.
//! - **Rollback metadata**: an event carrying a `rollback_token` keeps it on
//!   its record and is stamped with a checkpoint id.
//! - **Subscriptions**: actors subscribe to streams only through the broker
//!   (`TargetType::PluginEventStream`); accepted events are routed into a
//!   delivery queue keyed by trigger mode.
//!
//! Phase C (agent runtime) consumes `drain_deliveries()` — the delivery
//! record carries the trigger mode (`never`/`conversation`/`ambient`/`ask`)
//! so the runtime knows whether to inject context, trigger a turn, run an
//! ambient workflow, or prompt first. Until then deliveries accumulate here.

use crate::broker::{ActorType, GrantDuration};
use plexi_protocol::{EventStreamDecl, PayloadMode, PluginEventActor, TriggerMode};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

fn reserved_host_publisher(plugin_id: &str) -> bool {
    plugin_id == crate::host::pane_lifecycle::PUBLISHER
        || plugin_id == crate::host::command_view::PUBLISHER
}

// ── Validated event ──────────────────────────────────────────────────────────

/// A validated, host-accepted plugin event. Constructed only via
/// [`PluginTimeline::record_event`] so every record in the timeline passed the
/// required-field checks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginEventRecord {
    /// Host-assigned, unique within this timeline.
    pub event_id: u64,
    /// App that emitted the event (host-stamped, not plugin-supplied).
    pub plugin_id: String,
    /// Host-established context the emitting plugin instance lives in (stint
    /// 0724 Phase D) — the owning `Scope::PluginInstance` for reachability.
    /// Never plugin-supplied; resolved by the caller from
    /// `PlexiApp::origin_for_pane` at the point the event was recorded.
    pub owner_context_id: u64,
    /// Pane the emitting plugin instance lives in (host-stamped).
    pub pane_id: u64,
    /// Declared stream name, e.g. `move.played`.
    pub event: String,
    pub actor: PluginEventActor,
    /// Actor identity. Defaults to the emitting plugin id when not supplied.
    pub actor_id: String,
    /// Causal tool caller (e.g. `"agent:chess-opponent"`) when this event
    /// was emitted while servicing a `ToolCall`; `None` for organic events.
    pub caused_by: Option<String>,
    pub summary: String,
    /// Document, game, pane, or plugin-instance id.
    pub resource_id: String,
    /// Scope class of `resource_id` (`pane` when the plugin didn't say).
    pub resource_scope: String,
    pub revision_after: String,
    pub payload: Option<serde_json::Value>,
    pub state_ref: Option<String>,
    pub revision_before: Option<String>,
    pub rollback_token: Option<String>,
    pub changed_resources: Vec<String>,
    /// App's hint; the subscription's own trigger mode always wins.
    pub suggested_trigger: Option<TriggerMode>,
    /// RFC 3339.
    pub created_at: String,
}

/// Unvalidated emit payload — the wire shape of `HostRequest::EmitEvent`
/// plus the host-stamped identity of the emitter.
#[derive(Debug, Clone)]
pub struct EmittedEvent {
    pub event: String,
    pub actor: PluginEventActor,
    pub actor_id: Option<String>,
    pub caused_by: Option<String>,
    pub summary: String,
    pub resource_id: String,
    pub resource_scope: Option<String>,
    pub revision_after: String,
    pub payload: Option<serde_json::Value>,
    pub state_ref: Option<String>,
    pub revision_before: Option<String>,
    pub rollback_token: Option<String>,
    pub changed_resources: Vec<String>,
    pub suggested_trigger: Option<TriggerMode>,
}

/// Outcome of recording an event.
#[derive(Debug, Clone, PartialEq)]
pub struct EventOutcome {
    pub event_id: u64,
    /// Set when the event carried rollback metadata.
    pub checkpoint_id: Option<String>,
    /// Number of subscription deliveries queued for this event.
    pub deliveries_queued: usize,
}

// ── Subscriptions ────────────────────────────────────────────────────────────

/// A broker-granted subscription of one actor to one plugin's event stream(s).
/// Created only through [`PluginTimeline::add_subscription`], which callers must
/// gate behind a `TargetType::PluginEventStream` broker decision (see
/// `WASM plugin runtime::subscribe_event_stream`).
#[derive(Debug, Clone, Serialize)]
pub struct SubscriptionRecord {
    pub subscription_id: String,
    pub subscriber_type: ActorType,
    pub subscriber_id: String,
    /// App package identity whose events are subscribed.
    pub plugin_id: String,
    /// The concrete stream names this subscription delivers. An empty list
    /// delivers nothing: "all streams" is expanded to its declared members
    /// when the subscription is admitted (stint 1632).
    pub event_names: Vec<String>,
    pub payload_mode: PayloadMode,
    pub trigger_mode: TriggerMode,
    /// `None` = any resource the plugin emits on; `Some` = only that resource.
    pub resource_id: Option<String>,
    pub duration: GrantDuration,
    /// Host-established context the subscriber lives/acts in (stint 0724
    /// Phase D) — the viewer side of `evaluate_reach`. Never client-supplied;
    /// resolved by the caller from `PlexiApp::origin_for_pane` (or the
    /// equivalent host-trusted identity for non-pane subscribers) at the
    /// point the subscription was recorded.
    pub subscriber_context_id: u64,
    /// RFC 3339.
    pub created_at: String,
    /// The broker's permit to deliver to this subscriber. Routing and every
    /// drain check it, so deliveries stop once a pane subscriber's admitted
    /// incarnation or scope revision no longer holds (stint 1716).
    #[serde(skip)]
    pub permit: DeliveryPermit,
}

/// The permit a subscription and each of its queued deliveries carry.
pub type DeliveryPermit = crate::broker::permit::Permit<crate::broker::permit::DeliverEvents>;

/// A pane incarnation and the scope revision something was admitted under.
#[derive(Debug, Clone)]
pub struct AdmittedScope {
    pub(crate) authority: std::sync::Arc<crate::broker::pane_authority::LivePaneAuthority>,
    pub(crate) revision: u64,
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub(crate) enum AdmittedScopeError {
    #[error("pane {pane_id} was closed")]
    Revoked { pane_id: u64 },
    #[error(
        "pane {pane_id}'s scope changed when it was republished (revision {admitted} -> {current})."
    )]
    ScopeChanged {
        pane_id: u64,
        admitted: u64,
        current: u64,
    },
}

impl AdmittedScopeError {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Revoked { .. } => "revoked",
            Self::ScopeChanged { .. } => "scope_changed",
        }
    }

    /// Use for requests refused before their effect took place.
    pub(crate) fn request_error(self) -> String {
        match self {
            Self::Revoked { .. } => self.to_string(),
            Self::ScopeChanged { .. } => format!("{self} Please send the request again."),
        }
    }
}

impl From<AdmittedScopeError> for String {
    fn from(error: AdmittedScopeError) -> Self {
        error.request_error()
    }
}

impl AdmittedScope {
    pub(crate) fn of(
        authority: &std::sync::Arc<crate::broker::pane_authority::LivePaneAuthority>,
    ) -> Self {
        Self {
            revision: authority.scope().revision,
            authority: authority.clone(),
        }
    }

    /// The incarnation, while it is unrevoked and at the admitted revision.
    pub(crate) fn current(
        &self,
    ) -> Result<&std::sync::Arc<crate::broker::pane_authority::LivePaneAuthority>, AdmittedScopeError>
    {
        let pane_id = self.authority.pane_id();
        if self.authority.is_revoked() {
            return Err(AdmittedScopeError::Revoked { pane_id });
        }
        let current = self.authority.scope().revision;
        if current != self.revision {
            return Err(AdmittedScopeError::ScopeChanged {
                pane_id,
                admitted: self.revision,
                current,
            });
        }
        Ok(&self.authority)
    }
}

impl SubscriptionRecord {
    /// A subscription matches an event when: the publisher plugin-id matches,
    /// the event's owning scope is reachable from this subscriber's context
    /// (stint 0724 Phase D — same context only, since no cross-context grant
    /// is ever issued yet), the event name is one of the subscribed names
    /// (or the subscription covers all of the plugin's streams), and the
    /// resource filter (if any) matches.
    fn selects(&self, plugin_id: &str, record: &PluginEventRecord) -> bool {
        if self.plugin_id != plugin_id {
            return false;
        }
        let owner = crate::host::scope::Scope::PluginInstance {
            pane_id: record.pane_id,
            plugin_id: plugin_id.to_string(),
            context_id: record.owner_context_id,
        };
        if crate::host::scope::evaluate_reach(&owner, self.subscriber_context_id, None)
            != crate::host::scope::Reach::Allowed
        {
            return false;
        }
        if !self.event_names.contains(&record.event) {
            return false;
        }
        match &self.resource_id {
            None => true,
            Some(rid) => *rid == record.resource_id,
        }
    }

    fn delivery_target(&self) -> String {
        crate::broker::permit::DeliverEvents::target(
            self.subscriber_type,
            &self.subscriber_id,
            &self.plugin_id,
        )
    }

    pub(crate) fn recheck(&self) -> Result<(), crate::broker::permit::DeliveryRefused> {
        self.permit
            .check_subscription_emission(&self.delivery_target())
    }

    fn matches(&self, plugin_id: &str, record: &PluginEventRecord) -> bool {
        if !self.selects(plugin_id, record) {
            return false;
        }
        if let Err(refusal) = self
            .permit
            .check_emission(&self.delivery_target(), &record.event)
        {
            log::info!("plugin_timeline: withheld delivery: {refusal}");
            return false;
        }
        true
    }
}

/// One routed event awaiting consumption by the agent runtime (Phase C).
/// The payload is already shaped per the subscription's `payload_mode`, so
/// the runtime never sees more than the grant allows.
#[derive(Debug, Clone, Serialize)]
pub struct EventDelivery {
    pub delivery_id: u64,
    pub subscription_id: String,
    pub subscriber_type: ActorType,
    pub subscriber_id: String,
    pub trigger_mode: TriggerMode,
    pub plugin_id: String,
    pub event: String,
    pub event_id: u64,
    pub resource_id: String,
    pub actor: PluginEventActor,
    pub actor_id: String,
    /// Causal tool caller — agent runtimes must not trigger on deliveries
    /// the subscriber itself caused.
    pub caused_by: Option<String>,
    /// Always delivered — every mode but `off` includes the summary.
    pub summary: Option<String>,
    /// Present only for `payload_mode = full`.
    pub payload: Option<serde_json::Value>,
    /// Present only for `payload_mode = state_ref`.
    pub state_ref: Option<String>,
    /// RFC 3339.
    pub created_at: String,
    /// The subscription's permit, carried with the queued item so the drain
    /// re-validates it at hand-over.
    #[serde(skip)]
    pub permit: DeliveryPermit,
}

impl EventDelivery {
    fn target(&self) -> String {
        crate::broker::permit::DeliverEvents::target(
            self.subscriber_type,
            &self.subscriber_id,
            &self.plugin_id,
        )
    }

    pub(crate) fn recheck(&self) -> Result<(), crate::broker::permit::DeliveryRefused> {
        self.permit.check_emission(&self.target(), &self.event)
    }

    pub(crate) fn ready_to_emit(&self) -> bool {
        match self.recheck() {
            Ok(()) => true,
            Err(refusal) => {
                log::info!("plugin_timeline: withheld delivery: {refusal}");
                false
            }
        }
    }

    pub(crate) fn lifecycle_emission(&self, record: PluginEventRecord) -> LifecycleEmission {
        LifecycleEmission {
            result: Ok(record),
            target: self.target(),
            permit: self.permit.clone(),
        }
    }
}

/// A lifecycle result selected from retained state or a drained delivery.
/// Even a failed lookup holds the authority required to emit its result.
pub(crate) struct LifecycleEmission {
    pub(crate) result: Result<PluginEventRecord, String>,
    target: String,
    permit: DeliveryPermit,
}

impl LifecycleEmission {
    pub(crate) fn recheck(&self) -> Result<(), crate::broker::permit::DeliveryRefused> {
        self.permit
            .check_emission(&self.target, crate::host::pane_lifecycle::STREAM)
    }
}

/// How many recent events [`PluginTimeline`] keeps in memory. A host left open for
/// days would otherwise grow this without bound.
pub(crate) const EVENT_RING_CAP: usize = 4096;

// ── PluginTimeline ──────────────────────────────────────────────────────────────

/// Host-owned timeline of plugin events, subscriptions, and
/// pending deliveries. Shared as `Arc<Mutex<PluginTimeline>>`: production panes
/// all point at [`global()`], harness tests construct isolated instances.
#[derive(Debug, Default)]
pub struct PluginTimeline {
    /// `(context_id, plugin_id) -> stream name -> declaration`. Context-keyed
    /// (stint 0724 Phase D) so two contexts running the same `plugin_id` never
    /// share a stream namespace or clobber each other's schema — the
    /// cross-context bleed this phase fixes.
    streams: HashMap<(u64, String), HashMap<String, EventStreamDecl>>,
    /// Ring buffer of the most recent events (see [`EVENT_RING_CAP`]); the
    /// durable record is the session flight trace, not this window.
    events: VecDeque<PluginEventRecord>,
    /// Ring capacity; `0` (the `Default`) means [`EVENT_RING_CAP`].
    event_cap: usize,
    subscriptions: Vec<SubscriptionRecord>,
    deliveries: VecDeque<EventDelivery>,
    pane_locations: HashMap<u64, u64>,
    event_ready: Arc<Condvar>,
    next_event_id: u64,
    next_delivery_id: u64,
    next_checkpoint_seq: u64,
}

impl PluginTimeline {
    // ── Stream declaration ──────────────────────────────────────────────────

    /// Register a plugin's declared event streams, namespaced under the
    /// declaring instance's host-established `context_id` (stint 0724 Phase
    /// D) so the same `plugin_id` running in two different contexts never
    /// shares a stream namespace. Replaces any previous declaration for the
    /// same `(context_id, plugin_id, stream name)` (hot-reload friendly).
    /// Returns the names accepted; invalid declarations are rejected with a
    /// reason.
    pub fn declare_streams(
        &mut self,
        context_id: u64,
        plugin_id: &str,
        decls: Vec<EventStreamDecl>,
    ) -> Result<Vec<String>, String> {
        if reserved_host_publisher(plugin_id) {
            return Err("pane lifecycle publisher is reserved for the host".into());
        }
        self.declare_streams_inner(context_id, plugin_id, decls)
    }

    fn declare_streams_inner(
        &mut self,
        context_id: u64,
        plugin_id: &str,
        decls: Vec<EventStreamDecl>,
    ) -> Result<Vec<String>, String> {
        if decls.is_empty() {
            return Err("declare_event_streams: empty stream list".to_string());
        }
        let mut accepted = Vec::with_capacity(decls.len());
        for decl in &decls {
            if decl.name.trim().is_empty() {
                return Err("declare_event_streams: stream name must be non-empty".to_string());
            }
            if decl.name.trim() == "*" {
                return Err("declare_event_streams: '*' is not a valid stream name".to_string());
            }
            if !decl.schema.is_object() {
                return Err(format!(
                    "declare_event_streams: schema for '{}' must be a JSON object",
                    decl.name
                ));
            }
        }
        let entry = self
            .streams
            .entry((context_id, plugin_id.to_string()))
            .or_default();
        for decl in decls {
            accepted.push(decl.name.clone());
            entry.insert(decl.name.clone(), decl);
        }
        log::info!(
            "plugin_timeline: '{plugin_id}' (context={context_id}) declared event streams {accepted:?}"
        );
        Ok(accepted)
    }

    /// Every declared `(context_id, plugin_id, stream_name)` triple, sorted —
    /// the discovery surface for actors that subscribe at runtime (Phase D
    /// Assistant). Context-qualified since the same `plugin_id` may declare
    /// different streams/schemas in different contexts.
    pub fn all_declared_streams(&self) -> Vec<(u64, String, String)> {
        let mut out: Vec<(u64, String, String)> = self
            .streams
            .iter()
            .flat_map(|((context_id, app), m)| {
                m.keys()
                    .map(move |name| (*context_id, app.clone(), name.clone()))
            })
            .collect();
        out.sort();
        out
    }

    /// Declared streams for a plugin in one context (empty when none declared).
    #[cfg(test)]
    pub fn declared_streams(&self, context_id: u64, plugin_id: &str) -> Vec<&EventStreamDecl> {
        self.streams
            .get(&(context_id, plugin_id.to_string()))
            .map(|m| m.values().collect())
            .unwrap_or_default()
    }

    /// Whether `plugin_id` in `context_id` has declared a stream named `name` —
    /// an O(1) lookup (mirrors `record_event`'s declared-stream check), for
    /// callers that only need existence and not the full `EventStreamDecl`
    /// list.
    /// The streams `plugin_id` has declared in `context_id`, sorted.
    pub fn declared_stream_names(&self, context_id: u64, plugin_id: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .streams
            .get(&(context_id, plugin_id.to_string()))
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    pub fn has_stream(&self, context_id: u64, plugin_id: &str, name: &str) -> bool {
        self.streams
            .get(&(context_id, plugin_id.to_string()))
            .is_some_and(|m| m.contains_key(name))
    }

    // ── Event recording ─────────────────────────────────────────────────────

    /// Validate and record an emitted event. On success the event enters the
    /// timeline, creates a checkpoint when rollback metadata is present, and
    /// is routed to matching subscriptions. On failure nothing is recorded
    /// and the reason names the missing/invalid field.
    pub fn record_event(
        &mut self,
        context_id: u64,
        plugin_id: &str,
        pane_id: u64,
        emitted: EmittedEvent,
    ) -> Result<EventOutcome, String> {
        if reserved_host_publisher(plugin_id) {
            return Err("pane lifecycle publisher is reserved for the host".into());
        }
        self.record_event_inner(context_id, plugin_id, pane_id, emitted)
    }

    fn record_event_inner(
        &mut self,
        context_id: u64,
        plugin_id: &str,
        pane_id: u64,
        emitted: EmittedEvent,
    ) -> Result<EventOutcome, String> {
        // Required-field validation (spec: event name, actor, summary,
        // resource id, revision after).
        if emitted.event.trim().is_empty() {
            return Err("emit_event: 'event' name must be non-empty".to_string());
        }
        if emitted.summary.trim().is_empty() {
            return Err("emit_event: 'summary' must be non-empty".to_string());
        }
        if emitted.resource_id.trim().is_empty() {
            return Err("emit_event: 'resource_id' must be non-empty".to_string());
        }
        if emitted.revision_after.trim().is_empty() {
            return Err("emit_event: 'revision_after' must be non-empty".to_string());
        }
        // Streams must be declared (in this context, under this plugin_id) with
        // a schema before use.
        let declared = self
            .streams
            .get(&(context_id, plugin_id.to_string()))
            .is_some_and(|m| m.contains_key(&emitted.event));
        if !declared {
            return Err(format!(
                "emit_event: '{}' is not a declared event stream for plugin '{plugin_id}' \
                 in this context — declare it via declare_event_streams first",
                emitted.event
            ));
        }
        if let Some(scope) = &emitted.resource_scope {
            if scope.trim().is_empty() {
                return Err("emit_event: 'resource_scope' must be non-empty when set".to_string());
            }
        }

        self.next_event_id += 1;
        let record = PluginEventRecord {
            event_id: self.next_event_id,
            plugin_id: plugin_id.to_string(),
            owner_context_id: context_id,
            pane_id,
            event: emitted.event,
            actor: emitted.actor,
            actor_id: emitted.actor_id.unwrap_or_else(|| plugin_id.to_string()),
            caused_by: emitted.caused_by,
            summary: emitted.summary,
            resource_id: emitted.resource_id,
            resource_scope: emitted.resource_scope.unwrap_or_else(|| "pane".to_string()),
            revision_after: emitted.revision_after,
            payload: emitted.payload,
            state_ref: emitted.state_ref,
            revision_before: emitted.revision_before,
            rollback_token: emitted.rollback_token,
            changed_resources: emitted.changed_resources,
            suggested_trigger: emitted.suggested_trigger,
            created_at: crate::host::event_log::now_timestamp(),
        };

        // Rollback metadata → checkpoint id.
        let checkpoint_id = record.rollback_token.as_ref().map(|_| {
            self.next_checkpoint_seq += 1;
            let checkpoint_id = format!("ckpt-{}", self.next_checkpoint_seq);
            log::info!(
                "plugin_timeline: undo checkpoint {checkpoint_id} for '{}' ({} -> {})",
                record.plugin_id,
                record.revision_before.as_deref().unwrap_or("?"),
                record.revision_after
            );
            checkpoint_id
        });

        // Route to matching subscriptions.
        let deliveries_queued = self.route_to_subscriptions(plugin_id, &record);

        log::info!(
            "plugin_timeline: recorded '{}' event {} from '{plugin_id}' (resource={}, rev_after={}, \
             checkpoint={:?}, deliveries={deliveries_queued})",
            crate::host::guest_text::shown(&record.event),
            record.event_id,
            crate::host::guest_text::shown(&record.resource_id),
            crate::host::guest_text::shown(&record.revision_after),
            checkpoint_id,
            plugin_id = crate::host::guest_text::shown(plugin_id),
        );
        let outcome = EventOutcome {
            event_id: record.event_id,
            checkpoint_id,
            deliveries_queued,
        };
        crate::host::flight_recorder::record(
            "timeline_event",
            Some(record.owner_context_id),
            Some(record.pane_id),
            None,
            serde_json::to_value(&record).unwrap_or_else(|e| {
                log::warn!("plugin_timeline: flight record serialize failed: {e}");
                serde_json::Value::Null
            }),
        );
        self.push_event(record);
        self.event_ready.notify_all();
        Ok(outcome)
    }

    /// Append to the ring, evicting the oldest event once it is full.
    fn push_event(&mut self, record: PluginEventRecord) {
        let cap = if self.event_cap == 0 {
            EVENT_RING_CAP
        } else {
            self.event_cap
        };
        self.events.push_back(record);
        let mut evicted = 0usize;
        while self.events.len() > cap {
            self.events.pop_front();
            evicted += 1;
        }
        if evicted > 0 && self.next_event_id.is_multiple_of(1024) {
            log::info!(
                "plugin_timeline: event ring at capacity {cap}; evicted {evicted} (latest id {})",
                self.next_event_id
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn set_event_cap_for_test(&mut self, cap: usize) {
        self.event_cap = cap;
    }

    /// Host-only producer for the pane stream. Public plugin/CLI entry points
    /// reject this namespace; subscriptions use the ordinary scoped bus.
    pub(crate) fn record_pane_lifecycle(
        &mut self,
        context_id: u64,
        pane_id: u64,
        event: &crate::host::pane_lifecycle::PaneLifecycleEvent,
    ) -> Result<EventOutcome, String> {
        use crate::host::pane_lifecycle::{PUBLISHER, STREAM};
        if !self.has_stream(context_id, PUBLISHER, STREAM) {
            let schema = schemars::schema_for!(crate::host::pane_lifecycle::PaneLifecycleEvent);
            self.declare_streams_inner(
                context_id,
                PUBLISHER,
                vec![EventStreamDecl {
                    name: STREAM.into(),
                    schema: serde_json::to_value(schema).map_err(|error| error.to_string())?,
                    description: Some("Host pane lifecycle facts; payload schema_version=1".into()),
                }],
            )?;
        }
        let mut payload = serde_json::to_value(event).map_err(|error| error.to_string())?;
        payload["schema_version"] = serde_json::json!(1);
        payload["pane_id"] = serde_json::json!(pane_id);
        payload["context_id"] = serde_json::json!(context_id);
        let kind = payload["kind"].as_str().unwrap_or("unknown");
        let summary = format!("pane {pane_id}: {kind}");
        log::info!("pane_lifecycle: pane={pane_id} context={context_id} kind={kind}");
        self.record_event_inner(
            context_id,
            PUBLISHER,
            pane_id,
            EmittedEvent {
                event: STREAM.into(),
                actor: PluginEventActor::System,
                actor_id: Some(PUBLISHER.into()),
                caused_by: None,
                summary,
                resource_id: pane_id.to_string(),
                resource_scope: Some("pane".into()),
                revision_after: (self.next_event_id + 1).to_string(),
                payload: Some(payload),
                state_ref: None,
                revision_before: None,
                rollback_token: None,
                changed_resources: vec![],
                suggested_trigger: None,
            },
        )
    }

    /// Host-only producer for the command view. The payload is the agents API
    /// projection a follower sees without polling.
    pub(crate) fn record_command_view(
        &mut self,
        revision: u64,
        summary: &str,
        mut payload: serde_json::Value,
    ) -> Result<EventOutcome, String> {
        use crate::host::command_view::{PUBLISHER, STREAM};
        if !self.has_stream(0, PUBLISHER, STREAM) {
            self.declare_streams_inner(
                0,
                PUBLISHER,
                vec![EventStreamDecl {
                    name: STREAM.into(),
                    schema: serde_json::json!({"type": "object"}),
                    description: Some("Command view projection; one event per revision".into()),
                }],
            )?;
        }
        payload["schema_version"] = serde_json::json!(1);
        payload["revision"] = serde_json::json!(revision);
        log::info!("command_view: record revision={revision} {summary}");
        self.record_event_inner(
            0,
            PUBLISHER,
            0,
            EmittedEvent {
                event: STREAM.into(),
                actor: PluginEventActor::System,
                actor_id: Some(PUBLISHER.into()),
                caused_by: None,
                summary: summary.to_string(),
                resource_id: revision.to_string(),
                resource_scope: Some("command".into()),
                revision_after: revision.to_string(),
                payload: Some(payload),
                state_ref: None,
                revision_before: None,
                rollback_token: None,
                changed_resources: vec![],
                suggested_trigger: None,
            },
        )
    }

    fn route_to_subscriptions(&mut self, plugin_id: &str, record: &PluginEventRecord) -> usize {
        let mut queued = 0;
        let mut new_deliveries = Vec::new();
        for sub in self
            .subscriptions
            .iter()
            .filter(|s| s.matches(plugin_id, record))
        {
            // `never` = record in the timeline only — no delivery.
            if sub.trigger_mode == TriggerMode::Never {
                continue;
            }
            self.next_delivery_id += 1;
            let (summary, payload, state_ref) = match sub.payload_mode {
                PayloadMode::Off => (None, None, None),
                PayloadMode::Summary => (Some(record.summary.clone()), None, None),
                PayloadMode::Full => (Some(record.summary.clone()), record.payload.clone(), None),
                PayloadMode::StateRef => {
                    (Some(record.summary.clone()), None, record.state_ref.clone())
                }
            };
            new_deliveries.push(EventDelivery {
                delivery_id: self.next_delivery_id,
                subscription_id: sub.subscription_id.clone(),
                subscriber_type: sub.subscriber_type,
                subscriber_id: sub.subscriber_id.clone(),
                trigger_mode: sub.trigger_mode,
                plugin_id: plugin_id.to_string(),
                event: record.event.clone(),
                event_id: record.event_id,
                resource_id: record.resource_id.clone(),
                actor: record.actor,
                actor_id: record.actor_id.clone(),
                caused_by: record.caused_by.clone(),
                summary,
                payload,
                state_ref,
                created_at: record.created_at.clone(),
                permit: sub.permit.clone(),
            });
            queued += 1;
        }
        for d in new_deliveries {
            log::info!(
                "plugin_timeline: queued delivery {} of '{}' to {:?} '{}' (trigger={:?})",
                d.delivery_id,
                d.event,
                d.subscriber_type,
                d.subscriber_id,
                d.trigger_mode
            );
            self.deliveries.push_back(d);
        }
        queued
    }

    /// All recorded events (read-only, oldest first).
    #[cfg(test)]
    pub fn events(&self) -> &VecDeque<PluginEventRecord> {
        &self.events
    }

    /// Current pane ownership is host-established; records outlive ephemeral panes.
    pub(crate) fn locate_lifecycle_pane(&mut self, pane_id: u64, context_id: u64) {
        if self.pane_locations.insert(pane_id, context_id) != Some(context_id) {
            self.event_ready.notify_all();
        }
    }

    pub(crate) fn close_lifecycle_pane(&mut self, pane_id: u64) {
        if self.pane_locations.remove(&pane_id).is_some() {
            self.event_ready.notify_all();
        }
    }

    pub(crate) fn lifecycle_record(&self, event_id: u64) -> Option<&PluginEventRecord> {
        self.events
            .iter()
            .rev()
            .find(|event| event.event_id == event_id)
    }

    /// Called only after broker approval. Subscription registration precedes this
    /// snapshot; queued deliveries bridge any transition before the snapshot lock.
    pub(crate) fn lifecycle_snapshot(
        &self,
        subscription_id: &str,
        pane_id: u64,
        predicate: Option<&str>,
    ) -> Result<Option<LifecycleEmission>, String> {
        use crate::host::pane_lifecycle::{PUBLISHER, STREAM};
        let sub = self
            .subscription(subscription_id)
            .ok_or("lifecycle subscription is no longer active")?;
        if sub.plugin_id != PUBLISHER || !sub.event_names.iter().any(|name| name == STREAM) {
            return Err("not a pane lifecycle subscription".into());
        }
        let result = match self.select_lifecycle(sub, pane_id, predicate) {
            Ok(Some(record)) => Ok(record),
            Err(message) => Err(message),
            Ok(None) => return Ok(None),
        };
        Ok(Some(LifecycleEmission {
            result,
            target: sub.delivery_target(),
            permit: sub.permit.clone(),
        }))
    }

    fn select_lifecycle(
        &self,
        sub: &SubscriptionRecord,
        pane_id: u64,
        predicate: Option<&str>,
    ) -> Result<Option<PluginEventRecord>, String> {
        use crate::host::pane_lifecycle::{PUBLISHER, STREAM};
        let records = || {
            self.events.iter().rev().filter(|event| {
                event.plugin_id == PUBLISHER && event.event == STREAM && event.pane_id == pane_id
            })
        };
        let exited = records().find(|event| {
            event
                .payload
                .as_ref()
                .is_some_and(|payload| payload["kind"] == "exited")
        });
        let context_id = self
            .pane_locations
            .get(&pane_id)
            .copied()
            .or_else(|| exited.map(|event| event.owner_context_id))
            .ok_or("pane is closed or unknown and has no retained exit")?;
        if context_id != sub.subscriber_context_id {
            return Err("pane is outside the subscriber's context".into());
        }
        let record = if predicate == Some("exited") {
            exited
        } else {
            records().find(|event| {
                event.payload.as_ref().is_some_and(|payload| {
                    matches!(
                        payload["kind"].as_str(),
                        Some(
                            "agent_idle"
                                | "agent_working"
                                | "agent_blocked"
                                | "agent_reported"
                                | "session_started"
                                | "session_ended"
                                | "turn_finished"
                                | "turn_failed"
                                | "exited"
                        )
                    )
                })
            })
        };
        // Nothing after its exit can make a pane idle or blocked.
        let exited_last = record.is_some_and(|event| {
            event
                .payload
                .as_ref()
                .is_some_and(|payload| payload["kind"] == "exited")
        });
        if let Some(predicate @ ("idle" | "blocked")) = predicate {
            if exited_last {
                return Err(format!(
                    "the process in pane {pane_id} exited before it was {predicate}"
                ));
            }
        }
        Ok(record
            .filter(|event| {
                sub.selects(PUBLISHER, event)
                    && predicate.is_some_and(|predicate| lifecycle_matches(event, predicate))
            })
            .cloned())
    }

    // ── Subscriptions ───────────────────────────────────────────────────────

    pub(crate) fn subscription(&self, id: &str) -> Option<&SubscriptionRecord> {
        self.subscriptions
            .iter()
            .find(|sub| sub.subscription_id == id)
    }

    /// Add a broker-approved subscription. Callers MUST have evaluated a
    /// `TargetType::PluginEventStream` request to `Allow` first.
    pub fn add_subscription(&mut self, sub: SubscriptionRecord) {
        log::info!(
            "plugin_timeline: subscription {} — {:?} '{}' -> '{}' events {:?} \
             (payload={:?}, trigger={:?})",
            sub.subscription_id,
            sub.subscriber_type,
            sub.subscriber_id,
            sub.plugin_id,
            sub.event_names,
            sub.payload_mode,
            sub.trigger_mode
        );
        self.subscriptions.push(sub);
    }

    /// Active subscriptions (read-only).
    #[cfg(test)]
    pub fn subscriptions(&self) -> &[SubscriptionRecord] {
        &self.subscriptions
    }

    /// Remove every subscription owned by one subscriber and drop its queued
    /// deliveries. Returns `(subscriptions_removed, deliveries_dropped)`.
    /// Used when a subscriber instance re-registers from persisted grants
    /// (e.g. the Assistant pane reopening) so subscriptions leaked by a
    /// previous instance never duplicate deliveries.
    pub fn clear_subscriber(
        &mut self,
        subscriber_type: ActorType,
        subscriber_id: &str,
    ) -> (usize, usize) {
        let subs_before = self.subscriptions.len();
        self.subscriptions.retain(|s| {
            !(s.subscriber_type == subscriber_type && s.subscriber_id == subscriber_id)
        });
        let dels_before = self.deliveries.len();
        self.deliveries.retain(|d| {
            !(d.subscriber_type == subscriber_type && d.subscriber_id == subscriber_id)
        });
        let removed = (
            subs_before - self.subscriptions.len(),
            dels_before - self.deliveries.len(),
        );
        if removed != (0, 0) {
            log::info!(
                "plugin_timeline: cleared subscriber {subscriber_type:?} '{subscriber_id}' — \
                 {} subscription(s) removed, {} queued delivery(ies) dropped",
                removed.0,
                removed.1
            );
        }
        removed
    }

    /// Remove a subscription by id. Returns true when one was removed.
    pub fn remove_subscription(&mut self, subscription_id: &str) -> bool {
        let before = self.subscriptions.len();
        self.subscriptions
            .retain(|s| s.subscription_id != subscription_id);
        let removed = self.subscriptions.len() != before;
        if removed {
            log::info!("plugin_timeline: removed subscription {subscription_id}");
        }
        removed
    }

    /// Remove one subscription only when it belongs to the requesting actor.
    pub fn remove_subscription_for(
        &mut self,
        subscriber_type: ActorType,
        subscriber_id: &str,
        subscription_id: &str,
    ) -> Result<bool, String> {
        let Some(owner) = self
            .subscriptions
            .iter()
            .find(|subscription| subscription.subscription_id == subscription_id)
        else {
            return Ok(false);
        };
        if owner.subscriber_type != subscriber_type || owner.subscriber_id != subscriber_id {
            return Err(format!(
                "subscription '{subscription_id}' is owned by another actor"
            ));
        }
        Ok(self.remove_subscription(subscription_id))
    }

    // ── Delivery queue (Phase C seam) ───────────────────────────────────────

    /// Take all queued deliveries addressed to one subscriber. Subscriber
    /// panes call this each frame to receive `PlexiEvent::PluginEvent`s; the
    /// Phase C agent runtime consumes the same queue — `trigger_mode` tells
    /// it whether to inject and trigger a turn (`conversation`), run a
    /// bounded workflow (`ambient`), or prompt the user first (`ask`).
    ///
    /// Each delivery is checked at drain and retains its proof for the
    /// recipient's own emission check (stint 1716).
    pub fn take_deliveries_for(
        &mut self,
        subscriber_type: ActorType,
        subscriber_id: &str,
    ) -> Vec<EventDelivery> {
        let mut taken = Vec::new();
        let mut kept = VecDeque::with_capacity(self.deliveries.len());
        for d in self.deliveries.drain(..) {
            if d.subscriber_type != subscriber_type || d.subscriber_id != subscriber_id {
                kept.push_back(d);
                continue;
            }
            if d.ready_to_emit() {
                taken.push(d);
            }
        }
        self.deliveries = kept;
        taken
    }

    /// Socket consumers sleep on the timeline mutex, so publication and
    /// disconnect notifications cannot race the empty-queue check.
    pub(crate) fn event_ready(&self) -> Arc<Condvar> {
        Arc::clone(&self.event_ready)
    }

    pub(crate) fn has_deliveries_for(&self, actor: ActorType, id: &str) -> bool {
        self.deliveries
            .iter()
            .any(|d| d.subscriber_type == actor && d.subscriber_id == id)
    }

    /// Number of deliveries waiting without draining them.
    pub fn pending_delivery_count(&self) -> usize {
        self.deliveries.len()
    }
}

// ── Global shared instance ───────────────────────────────────────────────────

static GLOBAL_TIMELINE: OnceLock<Arc<Mutex<PluginTimeline>>> = OnceLock::new();

/// The host-wide shared timeline. Production `WASM plugin runtime`s all clone this
/// handle; tests construct isolated `Arc<Mutex<PluginTimeline>>`s instead.
pub fn global() -> Arc<Mutex<PluginTimeline>> {
    Arc::clone(GLOBAL_TIMELINE.get_or_init(|| Arc::new(Mutex::new(PluginTimeline::default()))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(name: &str) -> EventStreamDecl {
        EventStreamDecl {
            name: name.to_string(),
            schema: serde_json::json!({"type": "object"}),
            description: None,
        }
    }

    fn emitted(event: &str) -> EmittedEvent {
        EmittedEvent {
            event: event.to_string(),
            actor: PluginEventActor::User,
            actor_id: None,
            caused_by: None,
            summary: "White played e4".to_string(),
            resource_id: "game-abc".to_string(),
            resource_scope: Some("game".to_string()),
            revision_after: "rev-13".to_string(),
            payload: Some(serde_json::json!({"san": "e4"})),
            state_ref: Some("chess://game/abc/rev/13".to_string()),
            revision_before: Some("rev-12".to_string()),
            rollback_token: None,
            changed_resources: vec![],
            suggested_trigger: None,
        }
    }

    /// Default owning context for tests that don't care about cross-context
    /// behavior — one fixed value keeps every existing same-context
    /// assertion unchanged.
    const CTX: u64 = 1;
    /// A second, distinct context — used only by the cross-context tests.
    const OTHER_CTX: u64 = 2;

    fn timeline_with_stream() -> PluginTimeline {
        let mut t = PluginTimeline::default();
        t.declare_streams(CTX, "chess", vec![decl("move.played")])
            .unwrap();
        t
    }

    /// A fixture's permit, minted for its subscriber and publisher as they
    /// stand when it is added.
    fn permitted(mut sub: SubscriptionRecord) -> SubscriptionRecord {
        sub.permit = crate::broker::permit::delivery_fixture(
            sub.subscriber_type,
            &sub.subscriber_id,
            &sub.plugin_id,
            &sub.event_names,
        );
        sub
    }

    fn subscription(payload_mode: PayloadMode, trigger_mode: TriggerMode) -> SubscriptionRecord {
        SubscriptionRecord {
            subscription_id: "sub-1".to_string(),
            subscriber_type: ActorType::Agent,
            subscriber_id: "chess-opponent".to_string(),
            plugin_id: "chess".to_string(),
            event_names: vec!["move.played".to_string()],
            payload_mode,
            trigger_mode,
            resource_id: None,
            duration: GrantDuration::Session,
            subscriber_context_id: CTX,
            created_at: "2026-06-11T00:00:00Z".to_string(),
            permit: crate::broker::permit::delivery_fixture(
                ActorType::Agent,
                "chess-opponent",
                "chess",
                &["move.played".to_string()],
            ),
        }
    }

    #[test]
    fn pane_consumer_registration_queue_bridges_transient_match_before_snapshot() {
        use crate::host::pane_lifecycle::{
            PaneLifecycleEvent, Provenance, Source, PUBLISHER, STREAM,
        };
        let mut timeline = PluginTimeline::default();
        timeline.locate_lifecycle_pane(7, CTX);
        let mut sub = subscription(PayloadMode::Full, TriggerMode::Conversation);
        sub.plugin_id = PUBLISHER.into();
        sub.event_names = vec![STREAM.into()];
        sub.resource_id = Some("7".into());
        timeline.add_subscription(permitted(sub));
        let provenance = Provenance {
            source: Source::HostObservation,
            agent_label: "test".into(),
            session_id: None,
            raw_event: None,
        };
        let idle = timeline
            .record_pane_lifecycle(
                CTX,
                7,
                &PaneLifecycleEvent::AgentIdle {
                    provenance: provenance.clone(),
                },
            )
            .unwrap();
        timeline
            .record_pane_lifecycle(CTX, 7, &PaneLifecycleEvent::AgentWorking { provenance })
            .unwrap();
        assert!(timeline
            .lifecycle_snapshot("sub-1", 7, Some("idle"))
            .unwrap()
            .is_none());
        let queued = timeline.take_deliveries_for(ActorType::Agent, "chess-opponent");
        let matched = queued
            .iter()
            .filter_map(|d| timeline.lifecycle_record(d.event_id))
            .find(|event| lifecycle_matches(event, "idle"))
            .unwrap();
        assert_eq!(
            matched.event_id, idle.event_id,
            "registration must preserve a matching transition before the current snapshot"
        );
    }

    #[test]
    fn event_ring_evicts_oldest_and_keeps_newest_in_order() {
        let mut t = timeline_with_stream();
        t.set_event_cap_for_test(8);
        let mut ids = Vec::new();
        for _ in 0..20 {
            ids.push(
                t.record_event(CTX, "chess", 1, emitted("move.played"))
                    .unwrap()
                    .event_id,
            );
        }
        assert_eq!(t.events().len(), 8, "ring must stay at its cap");
        let kept: Vec<u64> = t.events().iter().map(|e| e.event_id).collect();
        assert_eq!(kept, ids[12..], "newest events survive, oldest first");
        assert!(
            t.lifecycle_record(ids[0]).is_none(),
            "evicted event is gone"
        );
        assert!(t.lifecycle_record(ids[19]).is_some());
    }

    #[test]
    fn event_ring_defaults_to_the_documented_capacity() {
        let mut t = timeline_with_stream();
        for _ in 0..(EVENT_RING_CAP + 10) {
            t.record_event(CTX, "chess", 1, emitted("move.played"))
                .unwrap();
        }
        assert_eq!(t.events().len(), EVENT_RING_CAP);
    }

    #[test]
    fn declare_rejects_empty_name_and_non_object_schema() {
        let mut t = PluginTimeline::default();
        assert!(t.declare_streams(CTX, "a", vec![]).is_err());
        assert!(t.declare_streams(CTX, "a", vec![decl(" ")]).is_err());
        let bad = EventStreamDecl {
            name: "x".to_string(),
            schema: serde_json::json!("not an object"),
            description: None,
        };
        assert!(t.declare_streams(CTX, "a", vec![bad]).is_err());
        assert!(
            t.declared_streams(CTX, "a").is_empty(),
            "nothing partial recorded"
        );
    }

    #[test]
    fn undeclared_stream_is_rejected() {
        let mut t = PluginTimeline::default();
        let err = t
            .record_event(CTX, "chess", 1, emitted("move.played"))
            .unwrap_err();
        assert!(err.contains("not a declared event stream"), "{err}");
        assert!(t.events().is_empty());
    }

    #[test]
    fn same_plugin_id_in_different_context_needs_its_own_declaration() {
        // Declaring "move.played" for "chess" in CTX must not make it usable
        // for the same plugin_id running in OTHER_CTX — stream namespace is
        // (context_id, plugin_id), not plugin_id alone.
        let mut t = timeline_with_stream();
        let err = t
            .record_event(OTHER_CTX, "chess", 99, emitted("move.played"))
            .unwrap_err();
        assert!(err.contains("not a declared event stream"), "{err}");
        assert!(t.declared_streams(OTHER_CTX, "chess").is_empty());
        assert!(!t.declared_streams(CTX, "chess").is_empty());
    }

    #[test]
    fn required_fields_are_enforced() {
        let mut t = timeline_with_stream();
        for (field, mutate) in [
            (
                "event",
                Box::new(|e: &mut EmittedEvent| e.event = String::new())
                    as Box<dyn Fn(&mut EmittedEvent)>,
            ),
            (
                "summary",
                Box::new(|e: &mut EmittedEvent| e.summary = "  ".to_string()),
            ),
            (
                "resource_id",
                Box::new(|e: &mut EmittedEvent| e.resource_id = String::new()),
            ),
            (
                "revision_after",
                Box::new(|e: &mut EmittedEvent| e.revision_after = String::new()),
            ),
        ] {
            let mut e = emitted("move.played");
            mutate(&mut e);
            let err = t.record_event(CTX, "chess", 1, e).unwrap_err();
            assert!(
                err.contains(field),
                "expected '{field}' in error, got: {err}"
            );
        }
        assert!(
            t.events().is_empty(),
            "rejected events must not be recorded"
        );
    }

    #[test]
    fn accepted_event_enters_timeline_without_checkpoint() {
        let mut t = timeline_with_stream();
        let out = t
            .record_event(CTX, "chess", 7, emitted("move.played"))
            .unwrap();
        assert_eq!(
            out.checkpoint_id, None,
            "no rollback metadata = no checkpoint"
        );
        assert_eq!(t.events().len(), 1);
        let rec = &t.events()[0];
        assert_eq!(rec.plugin_id, "chess");
        assert_eq!(rec.pane_id, 7);
        assert_eq!(rec.actor_id, "chess", "actor_id defaults to plugin_id");
        assert_eq!(rec.resource_scope, "game");
    }

    #[test]
    fn rollback_metadata_creates_checkpoint() {
        let mut t = timeline_with_stream();
        let mut e = emitted("move.played");
        e.rollback_token = Some("undo-abc".to_string());
        e.changed_resources = vec!["game-abc".to_string()];
        let out = t.record_event(CTX, "chess", 7, e).unwrap();
        assert!(
            out.checkpoint_id.is_some(),
            "rollback metadata must checkpoint"
        );
    }

    #[test]
    fn subscription_routing_filters_event_name_and_resource() {
        let mut t = timeline_with_stream();
        t.declare_streams(CTX, "chess", vec![decl("game.ended")])
            .unwrap();
        let mut sub = subscription(PayloadMode::Summary, TriggerMode::Conversation);
        sub.event_names = vec!["game.ended".to_string()];
        t.add_subscription(permitted(sub));

        // Non-matching event name → no delivery.
        let out = t
            .record_event(CTX, "chess", 1, emitted("move.played"))
            .unwrap();
        assert_eq!(out.deliveries_queued, 0);

        // Matching event name → delivery.
        let out = t
            .record_event(CTX, "chess", 1, emitted("game.ended"))
            .unwrap();
        assert_eq!(out.deliveries_queued, 1);

        // Resource-scoped subscription only matches its resource.
        let mut sub2 = subscription(PayloadMode::Summary, TriggerMode::Ask);
        sub2.subscription_id = "sub-2".to_string();
        sub2.resource_id = Some("game-other".to_string());
        t.add_subscription(sub2);
        let out = t
            .record_event(CTX, "chess", 1, emitted("move.played"))
            .unwrap();
        assert_eq!(
            out.deliveries_queued, 0,
            "resource mismatch must not deliver"
        );

        // Deliveries for someone else stay queued.
        assert!(t
            .take_deliveries_for(ActorType::Agent, "someone-else")
            .is_empty());
        assert_eq!(t.pending_delivery_count(), 1);

        let deliveries = t.take_deliveries_for(ActorType::Agent, "chess-opponent");
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].trigger_mode, TriggerMode::Conversation);
        assert_eq!(deliveries[0].subscriber_id, "chess-opponent");
        assert_eq!(t.pending_delivery_count(), 0);
    }

    #[test]
    fn never_trigger_records_timeline_only() {
        let mut t = timeline_with_stream();
        t.add_subscription(subscription(PayloadMode::Full, TriggerMode::Never));
        let out = t
            .record_event(CTX, "chess", 1, emitted("move.played"))
            .unwrap();
        assert_eq!(
            out.deliveries_queued, 0,
            "never = timeline only, no delivery"
        );
        assert_eq!(t.events().len(), 1);
        assert_eq!(t.pending_delivery_count(), 0);
    }

    #[test]
    fn payload_modes_shape_delivery() {
        let mut t = timeline_with_stream();
        for (i, mode) in [
            PayloadMode::Off,
            PayloadMode::Summary,
            PayloadMode::Full,
            PayloadMode::StateRef,
        ]
        .into_iter()
        .enumerate()
        {
            let mut sub = subscription(mode, TriggerMode::Ask);
            sub.subscription_id = format!("sub-{i}");
            t.add_subscription(sub);
        }
        let out = t
            .record_event(CTX, "chess", 1, emitted("move.played"))
            .unwrap();
        assert_eq!(out.deliveries_queued, 4);
        let d = t.take_deliveries_for(ActorType::Agent, "chess-opponent");
        // Off: nothing.
        assert!(d[0].summary.is_none() && d[0].payload.is_none() && d[0].state_ref.is_none());
        // Summary: summary only.
        assert!(d[1].summary.is_some() && d[1].payload.is_none() && d[1].state_ref.is_none());
        // Full: summary + payload.
        assert!(d[2].summary.is_some() && d[2].payload.is_some() && d[2].state_ref.is_none());
        // StateRef: summary + state_ref.
        assert!(d[3].summary.is_some() && d[3].payload.is_none() && d[3].state_ref.is_some());
    }

    #[test]
    fn remove_subscription_stops_routing() {
        let mut t = timeline_with_stream();
        t.add_subscription(subscription(PayloadMode::Summary, TriggerMode::Ambient));
        assert!(t.remove_subscription("sub-1"));
        assert!(!t.remove_subscription("sub-1"));
        let out = t
            .record_event(CTX, "chess", 1, emitted("move.played"))
            .unwrap();
        assert_eq!(out.deliveries_queued, 0);
    }

    #[test]
    fn remove_subscription_requires_matching_owner() {
        let mut timeline = timeline_with_stream();
        timeline.add_subscription(subscription(
            PayloadMode::Summary,
            TriggerMode::Conversation,
        ));

        let denied = timeline.remove_subscription_for(ActorType::Plugin, "other", "sub-1");
        assert!(denied.is_err());
        assert_eq!(timeline.subscriptions().len(), 1);

        let removed = timeline
            .remove_subscription_for(ActorType::Agent, "chess-opponent", "sub-1")
            .unwrap();
        assert!(removed);
        assert!(timeline.subscriptions().is_empty());
    }

    #[test]
    fn view_subscriptions_deliver_across_python_and_wasm_publishers() {
        let mut timeline = PluginTimeline::default();
        timeline
            .declare_streams(CTX, "python-notes", vec![decl("note.saved")])
            .unwrap();
        timeline
            .declare_streams(CTX, "wasm-counter", vec![decl("count.changed")])
            .unwrap();

        let mut wasm_subscriber = subscription(PayloadMode::Full, TriggerMode::Conversation);
        wasm_subscriber.subscription_id = "wasm-sub".to_string();
        wasm_subscriber.subscriber_type = ActorType::Plugin;
        wasm_subscriber.subscriber_id = "app-pane:41".to_string();
        wasm_subscriber.plugin_id = "python-notes".to_string();
        wasm_subscriber.event_names = vec!["note.saved".to_string()];
        timeline.add_subscription(permitted(wasm_subscriber));

        let mut python_subscriber = subscription(PayloadMode::Full, TriggerMode::Conversation);
        python_subscriber.subscription_id = "python-sub".to_string();
        python_subscriber.subscriber_type = ActorType::Plugin;
        python_subscriber.subscriber_id = "app-pane:42".to_string();
        python_subscriber.plugin_id = "wasm-counter".to_string();
        python_subscriber.event_names = vec!["count.changed".to_string()];
        timeline.add_subscription(permitted(python_subscriber));

        let mut python_event = emitted("note.saved");
        python_event.resource_id = "note-1".to_string();
        assert_eq!(
            timeline
                .record_event(CTX, "python-notes", 11, python_event)
                .unwrap()
                .deliveries_queued,
            1
        );
        let wasm_delivery = timeline.take_deliveries_for(ActorType::Plugin, "app-pane:41");
        assert_eq!(wasm_delivery.len(), 1);
        assert_eq!(wasm_delivery[0].event, "note.saved");

        let mut wasm_event = emitted("count.changed");
        wasm_event.resource_id = "counter-1".to_string();
        assert_eq!(
            timeline
                .record_event(CTX, "wasm-counter", 12, wasm_event)
                .unwrap()
                .deliveries_queued,
            1
        );
        let python_delivery = timeline.take_deliveries_for(ActorType::Plugin, "app-pane:42");
        assert_eq!(python_delivery.len(), 1);
        assert_eq!(python_delivery[0].event, "count.changed");

        assert!(timeline
            .remove_subscription_for(ActorType::Plugin, "app-pane:41", "wasm-sub")
            .unwrap());
        assert_eq!(
            timeline
                .record_event(CTX, "python-notes", 11, emitted("note.saved"))
                .unwrap()
                .deliveries_queued,
            0
        );
    }

    // ── Phase D: context-scoped stream ownership / reachability ─────────────

    /// The falsifying regression this phase fixes: the SAME `plugin_id`
    /// ("chess") runs once in `CTX` and once in `OTHER_CTX`. A subscriber
    /// whose own context is `CTX` must receive ONLY `CTX`'s emitted events —
    /// never `OTHER_CTX`'s — even though both declare identical stream names
    /// under the identical plugin_id. Before this phase, `SubscriptionRecord`
    /// carried no context dimension at all, so this delivery would have
    /// bled across contexts.
    #[test]
    fn cross_context_same_plugin_id_does_not_bleed_into_subscriber() {
        let mut t = PluginTimeline::default();
        t.declare_streams(CTX, "chess", vec![decl("move.played")])
            .unwrap();
        t.declare_streams(OTHER_CTX, "chess", vec![decl("move.played")])
            .unwrap();

        // Subscriber lives in CTX.
        let mut sub = subscription(PayloadMode::Full, TriggerMode::Conversation);
        sub.subscriber_context_id = CTX;
        t.add_subscription(sub);

        // CTX's own "chess" instance emits — must deliver.
        let out = t
            .record_event(CTX, "chess", 1, emitted("move.played"))
            .unwrap();
        assert_eq!(out.deliveries_queued, 1, "same-context event must deliver");

        // OTHER_CTX's "chess" instance (identical plugin_id, identical stream
        // name) emits — must NOT deliver to the CTX subscriber.
        let out = t
            .record_event(OTHER_CTX, "chess", 99, emitted("move.played"))
            .unwrap();
        assert_eq!(
            out.deliveries_queued, 0,
            "a different context's same-plugin_id event must never reach a subscriber \
             scoped to another context"
        );

        // Exactly the one CTX delivery is queued — never the OTHER_CTX one.
        let deliveries = t.take_deliveries_for(ActorType::Agent, "chess-opponent");
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].event_id, out.event_id - 1);
    }

    /// A subscriber scoped to `OTHER_CTX` is the symmetric case: it receives
    /// only `OTHER_CTX`'s events, never `CTX`'s.
    #[test]
    fn subscriber_in_other_context_only_sees_its_own_context_events() {
        let mut t = PluginTimeline::default();
        t.declare_streams(CTX, "chess", vec![decl("move.played")])
            .unwrap();
        t.declare_streams(OTHER_CTX, "chess", vec![decl("move.played")])
            .unwrap();

        let mut sub = subscription(PayloadMode::Full, TriggerMode::Conversation);
        sub.subscriber_context_id = OTHER_CTX;
        t.add_subscription(sub);

        let out = t
            .record_event(CTX, "chess", 1, emitted("move.played"))
            .unwrap();
        assert_eq!(
            out.deliveries_queued, 0,
            "CTX event must not reach OTHER_CTX subscriber"
        );

        let out = t
            .record_event(OTHER_CTX, "chess", 99, emitted("move.played"))
            .unwrap();
        assert_eq!(
            out.deliveries_queued, 1,
            "OTHER_CTX event must reach its own subscriber"
        );
    }

    /// Direct unit coverage of `SubscriptionRecord::matches`'s new
    /// `evaluate_reach` gate, independent of the higher-level `record_event`
    /// flow above — mirrors Phase C's `tool_dispatch.rs` test style.
    #[test]
    fn wildcard_is_not_a_declarable_stream_name() {
        let mut timeline = PluginTimeline::default();
        for name in ["*", " * "] {
            let refused = timeline.declare_streams(
                CTX,
                "chess",
                vec![EventStreamDecl {
                    name: name.to_string(),
                    schema: serde_json::json!({"type": "object"}),
                    description: None,
                }],
            );
            assert!(refused.is_err(), "'{name}' must be refused");
        }
        assert!(timeline.declared_stream_names(CTX, "chess").is_empty());
    }

    #[test]
    fn matches_rejects_cross_context_even_with_identical_plugin_and_event_name() {
        let mut same_context = subscription(PayloadMode::Full, TriggerMode::Conversation);
        same_context.subscriber_context_id = CTX;
        let mut cross_context = subscription(PayloadMode::Full, TriggerMode::Conversation);
        cross_context.subscriber_context_id = OTHER_CTX;

        let record = PluginEventRecord {
            event_id: 1,
            plugin_id: "chess".to_string(),
            owner_context_id: CTX,
            pane_id: 7,
            event: "move.played".to_string(),
            actor: PluginEventActor::User,
            actor_id: "chess".to_string(),
            caused_by: None,
            summary: "White played e4".to_string(),
            resource_id: "game-abc".to_string(),
            resource_scope: "game".to_string(),
            revision_after: "rev-13".to_string(),
            payload: None,
            state_ref: None,
            revision_before: None,
            rollback_token: None,
            changed_resources: vec![],
            suggested_trigger: None,
            created_at: "2026-06-11T00:00:00Z".to_string(),
        };

        assert!(same_context.matches("chess", &record));
        assert!(!cross_context.matches("chess", &record));
    }

    #[test]
    fn command_publisher_is_reserved_and_the_host_records_it() {
        let mut timeline = PluginTimeline::default();
        let refused = timeline
            .declare_streams(
                0,
                crate::host::command_view::PUBLISHER,
                vec![decl("command.view")],
            )
            .unwrap_err();
        assert!(refused.contains("reserved"), "{refused}");
        let outcome = timeline
            .record_command_view(3, "agent created", serde_json::json!({"agents": []}))
            .unwrap();
        assert!(outcome.event_id >= 1);
        assert!(timeline.has_stream(
            0,
            crate::host::command_view::PUBLISHER,
            crate::host::command_view::STREAM
        ));
    }
}

/// Predicates deliberately describe observed/reported state, never task verdicts.
pub(crate) fn lifecycle_matches(event: &PluginEventRecord, predicate: &str) -> bool {
    let kind = match predicate {
        "idle" => "agent_idle",
        "blocked" => "agent_blocked",
        "exited" => "exited",
        _ => return false,
    };
    event.plugin_id == crate::host::pane_lifecycle::PUBLISHER
        && event
            .payload
            .as_ref()
            .is_some_and(|payload| payload["kind"] == kind)
}
