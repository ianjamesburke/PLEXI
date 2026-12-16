//! Consent for the Python plugin capabilities in [`CONSENT_CAPABILITIES`]
//! (stints 1489 and 1238, decisions ledger rows 103 and 234).
//!
//! Each use is an ordinary broker request: `PermissionMonitor` admits it from
//! its grant store at the moment of the effect, or files a pending ask that
//! waits for a person. The pane keeps only the list of asks it waits on; it
//! holds no answers. The in-pane prompt renders a broker pending id, and a
//! click settles exactly that id through `approve_pending`.

use std::path::Path;
use std::sync::{Arc, MutexGuard};

use serde_json::Value;

use crate::app::permissions::Capability;
use crate::broker::gate::{AdmitRequest, PendingView, PermissionMonitor, UseDecision};
use crate::broker::permit::{mint_unbound, Coverage, Permit, UsePluginCapability};
use crate::broker::principal::{AdmissionTrace, Principal};
use crate::broker::{ActorScope, TargetType};
use crate::host::guest_text;

/// The capabilities a Python plugin is asked about in its pane, at use. None
/// of them enters the launch set, and declaring one mints no grant. A
/// capability neither here nor implicit keeps the launch-set rule until stint
/// 1238 moves it to broker admission.
pub(crate) const CONSENT_CAPABILITIES: [Capability; 15] = [
    Capability::NetHttp,
    Capability::FsRead,
    Capability::FsWrite,
    Capability::FsPick,
    Capability::AiQuery,
    Capability::SpawnView,
    Capability::PanesSpawn,
    Capability::PanesRead,
    Capability::PanesControl,
    Capability::TerminalBindings,
    Capability::PermissionsManage,
    Capability::LogsRead,
    Capability::PipeOpen,
    Capability::McpClient,
    Capability::AgentsFollow,
];

/// The raw id `show_notification` needs. It is not a [`Capability`], so no
/// manifest can declare it and the gate refuses it as undeclared.
pub(crate) const NOTIFY: &str = "notify";

/// Asks one pane may wait on at once. A plugin that keeps asking (a poll
/// timer) cannot grow the list without bound.
pub(crate) const MAX_PARKED: usize = 32;

/// The capabilities implicit when declared: the explicitly specified implicit
/// effects of decisions ledger row 234, decision 2. Neither protects anything
/// by itself. `timer` wakes the plugin, which the ungated render scheduling
/// already does; `cli.operations` only lets it ask for one exact operation.
/// No row is stored for them; a standing denial is read live at each use
/// ([`implicit`]).
const IMPLICIT_CAPABILITIES: [Capability; 2] = [Capability::Timer, Capability::CliOperations];

pub(crate) fn is_implicit_capability(capability: &str) -> bool {
    IMPLICIT_CAPABILITIES
        .iter()
        .any(|candidate| candidate.as_str() == capability)
}

/// Whether a Python plugin's `capability` is decided at each use. No such
/// capability enters the launch set, and declaring one stores no row.
pub(crate) fn decided_at_use(capability: &str) -> bool {
    is_consent_capability(capability) || is_implicit_capability(capability)
}

pub(crate) fn is_consent_capability(capability: &str) -> bool {
    capability == NOTIFY
        || CONSENT_CAPABILITIES
            .iter()
            .any(|candidate| candidate.as_str() == capability)
}

/// Why a consent capability was refused. Each reason has its own way back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The manifest does not declare it. Only the plugin author can fix this.
    Undeclared,
    /// Not the host process, so there is no permission monitor to ask.
    NotHost,
    /// The host has not stamped this pane's owner, so no ask can name it.
    NoPane,
    /// A stored denial; `entry_id` is the row `plexi permissions allow` takes.
    Stored { entry_id: String },
    /// This request was denied ("Deny once", or its pane's ask was retired).
    Denied,
    /// The admission could not be recorded (revoked in between, audit failed).
    NotRecorded(String),
    /// The grant was withdrawn between the admission and the effect.
    Withdrawn(String),
    /// Too many asks already wait in this pane.
    Backlog,
}

impl Refusal {
    fn mechanism(&self) -> &'static str {
        match self {
            Self::Undeclared => "python_undeclared",
            Self::NotHost => "python_not_host",
            Self::NoPane => "python_no_pane",
            Self::Stored { .. } => "grant_store",
            Self::Denied => "python_ask_denied",
            Self::NotRecorded(_) => "python_use_not_recorded",
            Self::Withdrawn(_) => "python_grant_withdrawn",
            Self::Backlog => "python_consent_backlog",
        }
    }
}

/// What the plugin is told when a consent capability is refused. Names the
/// capability and the way to allow it.
pub(crate) fn refusal_text(plugin_id: &str, capability: &str, refusal: &Refusal) -> String {
    match refusal {
        Refusal::Undeclared => format!("missing capability {capability}"),
        Refusal::NotHost => {
            format!("{capability} is unavailable: this process is not the Plexi host")
        }
        Refusal::NoPane => {
            format!("{capability} is unavailable: the host has not attached this pane yet")
        }
        Refusal::Stored { entry_id } if !entry_id.is_empty() => format!(
            "{capability} is denied for {plugin_id}. To allow it, use the Permissions plugin \
             or run `plexi permissions allow {entry_id}`."
        ),
        Refusal::Stored { .. } => format!(
            "{capability} is denied for {plugin_id}. To allow it, use the Permissions plugin \
             or `plexi permissions list`."
        ),
        Refusal::Denied => {
            format!("{capability} was denied for this request. {plugin_id} asks again next time.")
        }
        Refusal::NotRecorded(error) => {
            format!("{capability} was refused: the approval could not be recorded ({error})")
        }
        Refusal::Withdrawn(error) => format!("{capability} was refused: {error}"),
        Refusal::Backlog => format!(
            "{capability} request dropped: {MAX_PARKED} requests already wait for your answer"
        ),
    }
}

/// The approved host scope for `net.http`: the manifest's `allowed_hosts`
/// lowercased, trailing dot stripped, sorted, deduplicated and joined with
/// `,`; an empty list is `*`. The grant binds this string as its resource,
/// so any change to the list asks again. `http_host_allowed` enforces the
/// same slice per request, so the enforced list and the approved scope
/// cannot differ.
pub(crate) fn host_scope(allowed_hosts: &[String]) -> String {
    let mut hosts: Vec<String> = allowed_hosts
        .iter()
        .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
        .collect();
    hosts.sort();
    hosts.dedup();
    if hosts.is_empty() {
        "*".to_string()
    } else {
        hosts.join(",")
    }
}

/// Proof that the gate admitted this use. Only [`gate`] constructs it, and
/// every consent effect body takes one, so no handler can run a consent
/// effect without an admission.
pub(crate) struct Admitted {
    permit: Permit<UsePluginCapability>,
    target: String,
    capability: String,
    grant_id: String,
}

impl Admitted {
    /// This admission, held for one long use that commits many times.
    fn held(self) -> Self {
        let permit = self.permit.held_to(&self.grant_id);
        Self { permit, ..self }
    }

    pub(crate) fn capability(&self) -> &str {
        &self.capability
    }

    /// Ask the live broker again as the effect is handed over: bytes to the
    /// guest, a write to disk, a request to the network. The guard holds off
    /// revoke and reset until it is dropped; never hold it across a blocking
    /// wait.
    pub(crate) fn commit(&self) -> Result<MutexGuard<'_, ()>, Refusal> {
        self.permit
            .commit(&self.target, &self.capability)
            .map_err(|error| Refusal::Withdrawn(error.to_string()))
    }
}

pub(crate) enum Gate {
    Admitted(Admitted),
    /// A pending ask waits for a person.
    Waiting(String),
    Refused(Refusal),
}

/// One guest request for a consent capability, as the host knows it.
pub(crate) struct Request<'a> {
    pub plugin_id: &'a str,
    /// The host-derived package the pane runs ([`GuestOrigin::package`]):
    /// a remembered allow answers only this package (stint 1279 A2b).
    ///
    /// [`GuestOrigin::package`]: crate::host::plugin_admission::GuestOrigin::package
    pub package: &'a str,
    /// Host-stamped `(pane_id, context_id)`; `None` until `set_pipe_owner`.
    pub owner: Option<(u64, u64)>,
    pub workspace_root: &'a Path,
    pub declared: &'a [String],
    pub allowed_hosts: &'a [String],
    pub capability: &'a str,
    /// The guest message; its `request_id` is not part of the binding.
    pub message: &'a Value,
    /// `pycap_<uuid>`, kept for the life of the request.
    pub call_id: &'a str,
    /// Asks this pane already waits on, not counting this request.
    pub waiting: usize,
}

impl Request<'_> {
    fn principal(&self) -> Principal {
        Principal::plugin_in_pane(self.plugin_id, self.owner.map_or(0, |(pane, _)| pane))
    }

    fn host_scope(&self) -> Option<String> {
        (self.capability == Capability::NetHttp.as_str()).then(|| host_scope(self.allowed_hosts))
    }

    /// `{"host_scope": .., "request": <fingerprint of the message without
    /// its request_id>}`. "Grant once" binds this fingerprint.
    fn input_json(&self) -> String {
        let mut message = self.message.clone();
        if let Some(object) = message.as_object_mut() {
            object.remove("request_id");
        }
        let digest = crate::broker::gate::fingerprint_args(&message.to_string())
            .unwrap_or_else(|error| format!("unfingerprinted:{error}"));
        let mut input = serde_json::json!({ "request": digest });
        if let Some(scope) = self.host_scope() {
            input["host_scope"] = Value::String(scope);
        }
        input.to_string()
    }

    fn trace(&self, decision: &str, mechanism: &str, outcome_ref: &str) {
        AdmissionTrace {
            principal: &self.principal(),
            effect: self.capability,
            resource_class: "capability",
            decision,
            mechanism,
            call_id: self.call_id,
            outcome_ref,
        }
        .emit();
    }
}

/// Decide one use of a consent capability. Refuses without asking when the
/// capability is undeclared, or there is no monitor or pane owner. Otherwise
/// the monitor decides, and claims a one-shot grant in the same step, so two
/// uses never share one. A pane that already waits on [`MAX_PARKED`] asks is
/// refused only where a person would have to be asked. An admitted use is
/// recorded (`note_use`) before the effect runs.
pub(crate) fn gate(monitor: Option<&Arc<PermissionMonitor>>, request: &Request<'_>) -> Gate {
    let refuse = |refusal: Refusal| {
        request.trace("deny", refusal.mechanism(), "");
        Gate::Refused(refusal)
    };
    if !request
        .declared
        .iter()
        .any(|item| item == request.capability)
    {
        return refuse(Refusal::Undeclared);
    }
    let Some(monitor) = monitor else {
        return refuse(Refusal::NotHost);
    };
    let Some((pane_id, context_id)) = request.owner else {
        return refuse(Refusal::NoPane);
    };
    // A full pane files no ask that nothing waits on.
    let full = request.waiting >= MAX_PARKED;
    let decision = with_admit_request(request, pane_id, context_id, |req, ask| {
        if full {
            monitor.admit_plugin_use_unasked(req)
        } else {
            Some(monitor.admit_plugin_use(req, ask))
        }
    });
    let Some(decision) = decision else {
        return refuse(Refusal::Backlog);
    };
    match decision {
        UseDecision::Allowed {
            approved,
            grant_id,
            fingerprint,
            resource_id,
        } => {
            request.trace("allow", "grant_store", &format!("grant={grant_id}"));
            if let Err(error) = monitor.note_use(
                &crate::broker::principal::RecordOwner::stored(
                    crate::broker::ActorType::Plugin,
                    request.plugin_id,
                ),
                request.call_id,
                &grant_id,
                &fingerprint,
                &resource_id,
                "",
            ) {
                return refuse(Refusal::NotRecorded(error));
            }
            let target = format!("{}@pane:{pane_id}", request.plugin_id);
            let capability = request.capability.to_string();
            let coverage = Coverage::new(monitor.clone(), vec![(capability.clone(), *approved)]);
            Gate::Admitted(Admitted {
                permit: mint_unbound("plugin view", target.clone(), coverage),
                target,
                capability,
                grant_id,
            })
        }
        UseDecision::Required { pending_request_id } => Gate::Waiting(pending_request_id),
        UseDecision::Denied => Gate::Refused(Refusal::Stored {
            entry_id: deny_entry_id(monitor, request),
        }),
    }
}

/// Decide one use of a capability that is implicit when declared.
pub(crate) fn implicit(
    monitor: Option<&Arc<PermissionMonitor>>,
    request: &Request<'_>,
) -> Result<(), Refusal> {
    if !request
        .declared
        .iter()
        .any(|item| item == request.capability)
    {
        return Err(Refusal::Undeclared);
    }
    let monitor = monitor.ok_or(Refusal::NotHost)?;
    if monitor.withholds_capability(
        request.plugin_id,
        request.package,
        request.workspace_root,
        request.capability,
    ) {
        return Err(Refusal::Stored {
            entry_id: deny_entry_id(monitor, request),
        });
    }
    Ok(())
}

/// The exact broker request and typed ask for `request` from pane `pane_id`
/// in `context_id`, handed to `admit`.
fn with_admit_request<T>(
    request: &Request<'_>,
    pane_id: u64,
    context_id: u64,
    admit: impl FnOnce(AdmitRequest<'_>, &crate::broker::ask::Ask) -> T,
) -> T {
    let input = request.input_json();
    let ask =
        crate::broker::ask::Ask::capability(request.capability, request.host_scope().as_deref());
    admit(
        AdmitRequest {
            call_id: request.call_id,
            tool: request.capability,
            input_json: &input,
            principal: &Principal::plugin_in_pane(request.plugin_id, pane_id),
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: request.workspace_root,
            context_id,
            package_id: request.package,
            instance_id: pane_id,
            target_type: TargetType::Capability,
        },
        &ask,
    )
}

/// The decision on the exact request `gate` sends, without its pre-checks,
/// claim or use record.
#[cfg(test)]
pub(crate) fn admit_request(
    monitor: &PermissionMonitor,
    request: &Request<'_>,
    pane_id: u64,
    context_id: u64,
) -> crate::broker::gate::Admission {
    with_admit_request(request, pane_id, context_id, |req, ask| {
        monitor.admit_plugin_capability(req, ask)
    })
}

/// The stored denial that refused `request`, for `plexi permissions allow`.
fn deny_entry_id(monitor: &PermissionMonitor, request: &Request<'_>) -> String {
    let workspace = crate::platform::path::canonical_or_self(request.workspace_root)
        .display()
        .to_string();
    let scope = request.host_scope();
    let denials: Vec<_> = monitor
        .records_for(&request.principal())
        .entries()
        .into_iter()
        .filter(|entry| {
            entry.kind == "deny"
                && entry.actor_id == request.plugin_id
                && entry.tool == request.capability
                && entry.workspace == workspace
        })
        .collect();
    denials
        .iter()
        .find(|entry| entry.resource_id == scope)
        .or_else(|| denials.first())
        .map(|entry| entry.id.clone())
        .unwrap_or_default()
}

/// Trace and describe the refusal of a request that cannot wait its turn in a
/// full pane.
pub(crate) fn refuse_backlog(request: &Request<'_>) -> Refusal {
    request.trace("deny", Refusal::Backlog.mechanism(), "");
    Refusal::Backlog
}

/// Trace and describe the refusal of a waiting request whose ask was denied.
pub(crate) fn refuse_denied(request: &Request<'_>) -> Refusal {
    request.trace("deny", Refusal::Denied.mechanism(), "");
    Refusal::Denied
}

/// What is answered or sent in request order. A reply that names no request
/// is matched by order, per message kind; sends keep their order on their
/// connection, which the number names.
fn answered_in_order(message: &Value) -> Option<(&str, Option<u64>)> {
    let kind = message.get("type").and_then(Value::as_str)?;
    match kind {
        "file_read" | "file_write" | "read_host_log" => Some((kind, None)),
        "pipe_send" => Some((kind, message.get("generation").and_then(Value::as_u64))),
        _ => None,
    }
}

/// One request this pane waits on, or a run of requests it has refused whose
/// answers wait their turn.
pub(crate) struct Waiting {
    /// The broker ask. `None` while an earlier request of the same kind
    /// waits: it is decided when it becomes the first (`behind`).
    pub pending_id: Option<String>,
    /// Fresh per ask shown; the consent guard arms on it.
    pub prompt_seq: u64,
    pub capability: String,
    /// The request. A refused run keeps only what orders it.
    pub message: Value,
    /// The parsed command, for a request the dispatcher will serve.
    pub command: Option<crate::app::view_trait::ViewCommand>,
    pub call_id: String,
    /// How many requests of this kind were refused here for the backlog. Zero
    /// for a request that waits.
    pub refused: usize,
}

/// A host log follow: one use that answers every poll asking the same question
/// from the same place (stint 1238). Each poll commits its admission against
/// the live broker. "Grant once" is this one follow.
pub(crate) struct LogFollow {
    owner: Option<(u64, u64)>,
    workspace_root: std::path::PathBuf,
    message: Value,
    pub(crate) admitted: Admitted,
}

impl LogFollow {
    pub(crate) fn start(request: &Request<'_>, admitted: Admitted) -> Self {
        Self {
            owner: request.owner,
            workspace_root: request.workspace_root.to_path_buf(),
            message: request.message.clone(),
            admitted: admitted.held(),
        }
    }

    pub(crate) fn answers(&self, request: &Request<'_>) -> bool {
        self.owner == request.owner
            && self.workspace_root == request.workspace_root
            && self.message == *request.message
    }
}

/// An agent tree read or watch (stint 2200): one admission, held, that
/// answers every tree the host offers while the grant stands. Each delivery
/// commits against the live broker; an unchanged tree is not sent again.
pub(crate) struct AgentTreeFollow {
    pub(crate) admitted: Admitted,
    /// Keep sending changes after the first tree.
    pub(crate) watch: bool,
    /// The last tree sent, to send only changes.
    pub(crate) last_sent: Option<Value>,
    pub(crate) checked: Option<std::time::Instant>,
}

impl AgentTreeFollow {
    pub(crate) fn start(admitted: Admitted, watch: bool) -> Self {
        Self {
            admitted: admitted.held(),
            watch,
            last_sent: None,
            checked: None,
        }
    }
}

/// One pane's consent state: the asks it waits on, and the last decision that
/// could not be saved. Lives exactly as long as the pane.
#[derive(Default)]
pub(crate) struct PaneConsent {
    /// The profile's monitor, already opened by the launch gate; `None`
    /// outside the host, where every consent capability is refused.
    pub(crate) monitor: Option<Arc<PermissionMonitor>>,
    pub(crate) waiting: Vec<Waiting>,
    /// `(pending_id, error)` of a click whose decision was not saved. The
    /// prompt stays open and shows it.
    pub(crate) last_error: Option<(String, String)>,
    /// The host log follow this guest holds. Ends with the guest.
    pub(crate) log_follow: Option<LogFollow>,
    /// The agent tree read or watch this guest holds. Ends with the guest.
    pub(crate) agent_tree: Option<AgentTreeFollow>,
}

impl PaneConsent {
    pub(crate) fn for_profile() -> Self {
        Self {
            monitor: PermissionMonitor::loaded(&crate::config::config_dir()),
            ..Self::default()
        }
    }

    /// How many requests wait, not counting refused runs.
    pub(crate) fn asks(&self) -> usize {
        self.waiting
            .iter()
            .filter(|waiting| waiting.refused == 0)
            .count()
    }

    /// Refuse `message` for the backlog once every earlier request of its
    /// kind is answered. Consecutive refusals share one place in the list, so
    /// a plugin that keeps sending cannot grow it.
    pub(crate) fn refuse_in_turn(&mut self, capability: &str, message: &Value) {
        let kind = answered_in_order(message);
        if let Some(last) = self
            .waiting
            .iter_mut()
            .rev()
            .find(|waiting| answered_in_order(&waiting.message) == kind)
            .filter(|waiting| waiting.refused > 0)
        {
            last.refused += 1;
            return;
        }
        self.waiting.push(Waiting {
            pending_id: None,
            prompt_seq: crate::broker::consent::next_consent_request_id(),
            capability: capability.to_string(),
            message: match kind {
                Some((kind, None)) => serde_json::json!({ "type": kind }),
                Some((kind, generation)) => {
                    serde_json::json!({ "type": kind, "generation": generation })
                }
                None => Value::Null,
            },
            command: None,
            call_id: String::new(),
            refused: 1,
        });
    }

    /// Whether `message` must wait for one of the first `earlier` waiting
    /// requests, whose reply the guest expects first.
    pub(crate) fn behind(&self, message: &Value, earlier: usize) -> bool {
        answered_in_order(message).is_some_and(|kind| {
            self.waiting[..earlier]
                .iter()
                .any(|waiting| answered_in_order(&waiting.message) == Some(kind))
        })
    }

    /// The first ask whose broker pending row still exists, with that row.
    pub(crate) fn prompt(&self, principal: &Principal) -> Option<(&Waiting, PendingView)> {
        let monitor = self.monitor.as_deref()?;
        self.waiting.iter().find_map(|waiting| {
            monitor
                .records_for(principal)
                .pending_id(waiting.pending_id.as_deref()?)
                .map(|view| (waiting, view))
        })
    }
}

/// The words of the in-pane prompt. Every interpolated value is escaped.
fn describe(plugin_id: &str, capability: &str, host_scope: Option<&str>) -> Vec<String> {
    let plugin = guest_text::shown(plugin_id);
    let mut lines = vec![format!("{plugin} requests:")];
    match Capability::try_from(capability) {
        Ok(known) => lines.push(format!("{capability}: {}", known.description())),
        Err(_) => lines.push(guest_text::shown(capability)),
    }
    let days = crate::broker::gate::ALWAYS_TTL_SECS / (24 * 60 * 60);
    match host_scope {
        None => lines.push(format!(
            "Always allow saves this for {days} days, for {plugin} in this workspace."
        )),
        Some("*") => {
            lines.push("Hosts: any host (the manifest lists none)".to_string());
            lines.push(format!(
                "Always allow saves this for {days} days, for {plugin} in this workspace and any host."
            ));
        }
        Some(scope) => {
            let hosts: Vec<String> = scope.split(',').map(guest_text::shown).collect();
            // `http_host_allowed` also admits each host's subdomains.
            lines.push(format!("Hosts: {} and their subdomains", hosts.join(", ")));
            lines.push(format!(
                "Always allow saves this for {days} days, for {plugin} in this workspace and these hosts only."
            ));
        }
    }
    lines
}

/// The prompt body, one caption per line, read from the pending row: the
/// plugin, capability and host list the grant will be built from.
pub(crate) fn prompt_lines(view: &PendingView) -> Vec<String> {
    let scope = (view.tool == Capability::NetHttp.as_str())
        .then(|| view.resource_id.as_deref().unwrap_or_default());
    describe(&view.actor_id, &view.tool, scope)
}
