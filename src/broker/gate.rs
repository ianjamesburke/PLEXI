//! Mandatory permission monitor for every tool dispatch.
//!
//! Constructors of `ToolDispatcher` take an `Arc<PermissionMonitor>`. Admission
//! compares the full exact binding (actor trust, workspace, resource, package,
//! instance, argument fingerprint, session, expiry). Schema-0 grants never
//! match. Revoke and commit share one admission lock.

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicI64;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::consent::{CoveredDecision, DecisionEvidence};
use super::staged::{Persist, Unsaved};
use super::{
    insert_row, upsert_capability_row, ActorScope, ActorType, Decision, ExactBinding,
    GrantDuration, GrantRecord, GrantSource, GrantStore, InspectionReason, PermissionInspection,
    PermissionRequest, ResourceScope, TargetType,
};

const SCHEMA: u32 = 1;
use super::principal::{PanePrincipal, Principal, RecordOwner};

pub(crate) const ALWAYS_TTL_SECS: i64 = 30 * 24 * 60 * 60;

/// A standing grant in a delegation ceiling. A child cannot outlive the
/// decision or the run the delegator holds it under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CeilingRow {
    pub(crate) tool: String,
    pub(crate) decision: Decision,
    pub(crate) duration: GrantDuration,
    pub(crate) expires_at: Option<i64>,
    pub(crate) bound_run: Option<String>,
}

/// One Assistant decision and the evidence that covers it.
pub(crate) struct AssistantGrantWrite<'a, 'e> {
    pub(crate) actor_id: &'a str,
    pub(crate) actor_scope: ActorScope,
    pub(crate) target_type: TargetType,
    pub(crate) target: &'a str,
    pub(crate) duration: GrantDuration,
    pub(crate) source: GrantSource,
    pub(crate) decision: Decision,
    pub(crate) evidence: Option<CoveredDecision<'e>>,
}

pub(crate) enum AssistantGrantSave {
    /// Session and Once decisions stay in memory.
    Live,
    /// A failed save is the caller's error.
    Required,
}

/// What an Assistant revoke did.
pub(crate) struct AssistantRevoke {
    pub(crate) removed: usize,
    pub(crate) unsubscribed: usize,
    /// Stored blocks that still stand.
    pub(crate) kept: usize,
    /// What was removed may come back after a restart.
    pub(crate) owed: bool,
    /// Part of the revoke is not saved: the text for the person.
    pub(crate) error: Option<String>,
}

/// What one audited revoke did (stint 1288).
pub(super) struct Revoked {
    /// Owner of the first row it named; `None` when it only retried a save.
    actor: Option<RecordOwner>,
    /// Rows taken out of the staged change.
    removed: usize,
    /// Blocks left standing because their `revoked` row was not written.
    unrecorded: usize,
    audited: Result<(), String>,
    saved: Result<(), Unsaved>,
}

impl Revoked {
    /// What the person is told about revoking `name`, when anything failed.
    fn problem(&self, name: &str) -> Option<String> {
        let mut parts = Vec::new();
        if let Err(error) = &self.audited {
            if self.removed > 0 {
                parts.push(format!(
                    "Revoked now. The audit log could not record it: {error}."
                ));
            }
            if self.unrecorded > 0 {
                parts.push(format!(
                    "The denial still stands because the change could not be recorded: {error}."
                ));
            }
        }
        if let Err(unsaved) = &self.saved {
            parts.push(unsaved.revoke_message(name));
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }
}

/// An Assistant decision that is not saved.
#[derive(Debug)]
pub(crate) struct AssistantUnsaved {
    pub(crate) message: String,
    /// It is in effect until a restart.
    pub(crate) live: bool,
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum TestGrantSeed {
    Live,
    Seal,
    /// Fixtures that need an old row shape the current writer rejects.
    ReplaceLive,
}

/// Process cache so Assistant, AgentHost, MCP, and `plexi plugin call` in one
/// profile share grants. Tests with distinct profile directories stay isolated.
fn monitors() -> &'static Mutex<std::collections::HashMap<PathBuf, Arc<PermissionMonitor>>> {
    static MONITORS: OnceLock<Mutex<std::collections::HashMap<PathBuf, Arc<PermissionMonitor>>>> =
        OnceLock::new();
    MONITORS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalChoice {
    Once,
    Session,
    Always,
    /// Different arguments for the same actor, context, plugin instance and resource,
    /// until this host session ends.
    AllowTool,
    /// Refuse this call only. The next call asks again.
    Deny,
    /// Store a tool-scoped deny until a person resets or allows it.
    DenyAlways,
}

/// One host record for everything waiting on the human.
///
/// Each-time and time-boxed sign-off live on the Touch ID spike. This gate
/// files click approvals, agent questions, and blocked runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeedsYouKind {
    ApprovalClick,
    Question,
    BlockedRun,
    /// An agent asked to widen a permission. Approval applies the change.
    PermissionChange,
    /// A broker refusal (e.g. ungranted tool on `agent delegate` or a member
    /// calling a denied/ungranted tool). Resolving with Allow from the
    /// desktop grants that tool for that run only.
    PermissionRequest,
    /// A grant, deny, or audit file failed its integrity check.
    /// Resolving it does not mint a grant.
    Integrity,
    /// The permission MAC key could not be read, and rotating it needs a
    /// keychain prompt. Approving retries the read with prompts allowed, or
    /// rotates the key and reseals grants when the old secret stays unreadable.
    /// It does not mint a grant.
    Keychain,
    /// A human-started agent finished via `plexi agent done`. Opening or
    /// dismissing the result settles the item and never mints a grant.
    AgentDone,
    /// A request to turn experiments on in the host-sealed policy (stint
    /// 1288). Approval seals them; `run_tag` names them.
    PolicyChange,
}

impl NeedsYouKind {
    /// True when approving the item changes authority: it grants a call, a
    /// widened permission, or a tool for a run. Such an item lives only in
    /// the memory of the host session that filed it; a restore retires it
    /// (stint 1624).
    pub(crate) fn mints_authority(self) -> bool {
        match self {
            Self::ApprovalClick
            | Self::PermissionChange
            | Self::PermissionRequest
            | Self::PolicyChange => true,
            Self::Question
            | Self::BlockedRun
            | Self::Integrity
            | Self::Keychain
            | Self::AgentDone => false,
        }
    }
}

/// Shown when saved permissions cannot load because the seal key is unreadable.
pub(crate) const KEYCHAIN_ACCESS_SUMMARY: &str =
    "Plexi needs Keychain access to load or replace your local permission signing key (used to verify saved tool approvals and audit logs). Approve to unlock your saved permissions, or deny to start with a fresh signing key.";

/// A durable grant did not reach disk. Callers show this to the user and the
/// agent and do not record an allow.
pub(crate) fn grant_not_saved(detail: &str) -> String {
    format!("grant was not saved: {detail}. The permission was not denied.")
}

impl NeedsYouKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ApprovalClick => "approval_click",
            Self::Question => "question",
            Self::BlockedRun => "blocked_run",
            Self::PermissionChange => "permission_change",
            Self::PermissionRequest => "permission_request",
            Self::Integrity => "integrity",
            Self::Keychain => "keychain",
            Self::AgentDone => "agent_done",
            Self::PolicyChange => "policy_change",
        }
    }

    fn is_approval(self) -> bool {
        matches!(self, Self::ApprovalClick)
    }

    /// The one rule for who may settle an item of this kind.
    ///
    /// A real click in the host window may approve or deny every kind.
    /// Every other surface (command socket, terminal, agent pane) may
    /// never approve, and may not deny an integrity alert or a keychain
    /// prompt: acknowledging a seal fault or declining Keychain recovery is a
    /// decision for the person at the desktop.
    pub fn surface_may_resolve(self, surface: ResolveSurface, approve: bool) -> bool {
        match surface {
            ResolveSurface::Desktop => true,
            ResolveSurface::Socket => !approve && !matches!(self, Self::Integrity | Self::Keychain),
        }
    }
}

/// Where a Needs-you decision came from. Callers name the surface; the
/// broker applies `NeedsYouKind::surface_may_resolve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveSurface {
    /// A real (non-synthetic) pointer click or key in the host window.
    Desktop,
    /// The command socket: a terminal, an agent pane, or any script.
    Socket,
}

impl ResolveSurface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Socket => "socket",
        }
    }
}

/// Why a surface-aware resolve did not settle the item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NeedsYouResolveError {
    /// The surface may not make this decision. The item stays open and the
    /// audit records the refusal.
    Refused,
    /// The decision was allowed but could not be applied.
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeedsYouResolution {
    Approved,
    Denied,
    Acknowledged,
    /// The host closed it because the ask or entry it named no longer exists
    /// (stint 1383). No person decided it.
    Retired,
}

impl NeedsYouResolution {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Acknowledged => "acknowledged",
            Self::Retired => "retired",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NeedsYouDetails {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claude_questions: Vec<NeedsYouQuestion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_free_text: bool,
    /// The choice the filer recommends; always one of `choices`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommend: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preview_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The agent filed this as a question of its own, so its later state
    /// reports do not end it. Unset: a state report filed it and ends it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_ask: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NeedsYouQuestion {
    pub question: String,
    pub header: String,
    pub options: Vec<NeedsYouChoice>,
    #[serde(default, rename = "multiSelect")]
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NeedsYouChoice {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NeedsYouRecord {
    pub id: String,
    pub kind: NeedsYouKind,
    #[serde(serialize_with = "RecordOwner::serialize_label")]
    pub actor: RecordOwner,
    pub resource: String,
    pub summary: String,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub run_tag: Option<String>,
    pub resolution: Option<NeedsYouResolution>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub details: Option<NeedsYouDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// An approval's typed scopes and offered lifetimes (stint 2038).
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub ask: Option<super::ask::Ask>,
}

impl NeedsYouRecord {
    pub(crate) fn is_claude_question(&self) -> bool {
        self.kind == NeedsYouKind::Question
            && self
                .details
                .as_ref()
                .is_some_and(|details| !details.claude_questions.is_empty())
    }

    /// A question with nothing to pick: the person types the answer in the pane.
    pub(crate) fn is_typed_question(&self) -> bool {
        self.kind == NeedsYouKind::Question
            && !self.is_claude_question()
            && self
                .details
                .as_ref()
                .is_none_or(|details| details.choices.is_empty())
    }
}

/// What happened to a pane's agent that may end its open questions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentQuestionEnd {
    /// A non-attention state report, such as a finished tool call.
    StateReport,
    /// A prompt started a new turn in the pane.
    TurnStarted,
    /// The shell that started the agent sent it a message.
    ShellMessage,
    AgentDone,
    AgentExited,
    Reply,
}

const AGENT_EXIT_WITHDRAWAL: &str = "withdrawn:agent_exited";

impl AgentQuestionEnd {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::StateReport => "state_report",
            Self::TurnStarted => "turn_started",
            Self::ShellMessage => "shell_message",
            Self::AgentDone => "agent_done",
            Self::AgentExited => "agent_exited",
            Self::Reply => "reply",
        }
    }

    fn ends(self, row: &NeedsYouRecord) -> bool {
        let Some(details) = row.details.as_ref().filter(|details| details.explicit_ask) else {
            return self != Self::ShellMessage;
        };
        match self {
            Self::StateReport => false,
            // With no choices the person answers by typing to the agent.
            Self::TurnStarted | Self::ShellMessage => details.choices.is_empty(),
            Self::AgentDone | Self::AgentExited | Self::Reply => true,
        }
    }
}

/// Outcome of [`PermissionMonitor::request_experiment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyRequest {
    Applied,
    NeedsYou(String),
    Failed(String),
}

/// A question or a blocked run filed by the host. Approvals are filed by the gate.
#[derive(Debug, Clone)]
pub struct NeedsYouFile {
    pub kind: NeedsYouKind,
    pub actor: RecordOwner,
    pub resource: String,
    pub summary: String,
    pub expires_at: Option<i64>,
    pub run_tag: Option<String>,
}

/// Terminal or active state of a durable run / continuation record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContinuationState {
    Queued,
    Running,
    WaitingUser,
    Paused,
    Completed,
    Failed,
    Canceled,
    OutcomeUnknown,
}

impl ContinuationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::WaitingUser => "waiting_user",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }

    pub fn is_in_flight(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Running | Self::WaitingUser | Self::Paused
        )
    }
}

/// Host-owned durable continuation record linking a waiting turn or plugin tool
/// mutation to its session, pane/context, resource/revision, `Needs you` item,
/// and terminal receipt.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationRecord {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<u64>,
    #[serde(serialize_with = "RecordOwner::serialize_label")]
    pub actor: RecordOwner,
    pub target_resource: String,
    /// Exact request binding, when this continuation represents a pane send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_you_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_condition: Option<String>,
    pub state: ContinuationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<NeedsYouResolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
    pub origin_session: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PaneSendClaim {
    Claimed(RunHandle),
    Completed,
    Conflict,
    Waiting,
    OutcomeUnknown,
    Failed,
}

/// What happened to the run that was waiting.
///
/// `unblocked` means this host process still owns that run, so the decision
/// applies to it. `outcome_unknown` means the run was filed by a host process
/// that is gone: the decision is recorded and the item is not dropped, and the
/// host does not claim the original run observed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Unblocked,
    OutcomeUnknown,
    /// The original waiter ended before the decision; no operation was sent.
    RetryRequired,
    /// A host-owned operation was denied and cannot be retried under this ID.
    Canceled,
    /// The permission change named an ask or entry that no longer exists:
    /// nothing was changed (stint 1383).
    AskGone,
    /// The person dismissed the question; it has no answer.
    Dismissed,
}

impl RunOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unblocked => "unblocked",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::RetryRequired => "retry_required",
            Self::Canceled => "canceled",
            Self::AskGone => "ask_gone",
            Self::Dismissed => "dismissed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsYouReceipt {
    pub id: String,
    pub resolution: NeedsYouResolution,
    pub already: bool,
    pub run_outcome: RunOutcome,
}

#[derive(Debug, Clone)]
struct PendingWiden {
    entry_id: String,
    action: String,
    /// The duration the prompt showed; an approval applies exactly it.
    duration: ApprovalChoice,
}

/// What a restore installed: every id the journal held open, and the
/// authority items among them, which the restore retires.
#[derive(Default)]
struct InstalledQueue {
    open: std::collections::BTreeSet<String>,
    retired: Vec<String>,
    rebound: bool,
    live_senders: std::collections::HashMap<String, PanePrincipal>,
}

/// One row the Permissions plugin and `plexi permissions list` share.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PermissionEntry {
    #[serde(skip)]
    owner: RecordOwner,
    pub id: String,
    /// `allow`, `in use`, `deny`, `pending`, or inactive `history`.
    pub kind: String,
    /// `once`, `pane`, `session`, `until`, `always`, or `ask`.
    pub duration: String,
    pub actor_type: String,
    pub actor_id: String,
    pub tool: String,
    pub resource_id: Option<String>,
    pub resource_scope: String,
    pub package_id: String,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub when: String,
    pub source: String,
    pub workspace: String,
    pub summary: String,
}

/// Capability rows a launch planned to auto-grant, written only by
/// [`PermissionMonitor::commit_capability_mint`] once the guest has started
/// (stint 1733). Dropping it writes nothing.
#[derive(Debug)]
#[must_use = "commit the mint once the guest has started, or drop it to write nothing"]
pub struct CapabilityMint {
    plugin: super::principal::PluginInstance,
    package: String,
    workspace_root: std::path::PathBuf,
    capability_ids: Vec<String>,
}

impl CapabilityMint {
    /// The capabilities this mint grants.
    pub fn capability_ids(&self) -> impl Iterator<Item = &str> {
        self.capability_ids.iter().map(String::as_str)
    }
}

/// Who is asking to change a stored permission. No caller is the human:
/// `allow` and `reset` always file Needs you, and only a desktop click
/// applies them (stints 1264, 1271, 1285).
#[derive(Debug, Clone)]
pub struct PermissionCaller {
    pub owner: RecordOwner,
    /// Whose rows a `revoke` applies to directly. Revoking another
    /// principal's row files Needs you like a widening.
    pub revoke_scope: RevokeScope,
}

/// Whose stored permissions a caller may revoke without a desktop click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeScope {
    /// Only rows whose actor is the caller's own.
    Own,
    /// Any row: the bundled Permissions view, a host surface the person
    /// drives (`permission_ui_trust`).
    Any,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PermissionMutation {
    Applied {
        entry_id: String,
    },
    NeedsYou {
        needs_you_id: String,
        entry_id: String,
    },
    Missing {
        entry_id: String,
    },
    Rejected {
        entry_id: String,
        error: String,
    },
}

/// One painted permission-sheet button, in window points.
#[derive(Debug, Clone)]
struct SheetButton {
    label: String,
    bounds: [f64; 4],
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PendingView {
    #[serde(skip)]
    pub owner: RecordOwner,
    pub pending_request_id: String,
    pub actor_id: String,
    pub tool: String,
    pub resource_id: Option<String>,
    pub args_fingerprint: String,
    /// The workspace the decision binds.
    pub workspace_root: PathBuf,
    /// What the ask would allow, and the lifetimes the broker accepts.
    pub ask: super::ask::Ask,
    pub allow_tool: bool,
    pub context_id: Option<u64>,
    pub instance_id: Option<u64>,
}

#[derive(Clone)]
struct Pending {
    id: String,
    binding: ExactBinding,
    tool: String,
    ask: super::ask::Ask,
    created_at: i64,
}

/// A tool was handed off and its returned outcome was withheld.
pub(crate) const RESULT_WITHHELD: &str = "result_withheld";

#[derive(Debug, Clone, serde::Deserialize)]
pub struct AuditFact {
    pub kind: String,
    pub actor: RecordOwner,
    pub call_id: String,
    pub grant_id: String,
    pub resource_id: String,
    pub args_fingerprint: String,
    pub operation_id: String,
    pub decision: String,
    #[serde(default)]
    pub revision_before: String,
    #[serde(default)]
    pub revision_after: String,
}

/// In-memory audit window size for [`PermissionMonitor`].
pub(crate) const AUDIT_MEM_CAP: usize = 4096;

pub(crate) struct Records<'a> {
    monitor: &'a PermissionMonitor,
    access: RecordAccess,
}

enum RecordAccess {
    Host,
    Requester(RecordOwner),
}

impl Records<'_> {
    fn visible(&self, actor: &RecordOwner) -> bool {
        match &self.access {
            RecordAccess::Host => true,
            RecordAccess::Requester(owner) => owner == actor,
        }
    }

    pub(crate) fn entries(&self) -> Vec<PermissionEntry> {
        self.monitor
            .list_entries()
            .into_iter()
            .filter(|row| self.visible(&row.owner))
            .collect()
    }

    pub(crate) fn open(&self) -> Vec<NeedsYouRecord> {
        self.monitor
            .open_needs_you()
            .into_iter()
            .filter(|row| self.visible(&row.actor))
            .collect()
    }

    pub(crate) fn pending_in_workspace(&self, workspace: &Path) -> Vec<PendingView> {
        self.monitor
            .list_pending_in_workspace(workspace)
            .into_iter()
            .filter(|row| self.visible(&row.owner))
            .collect()
    }

    pub(crate) fn pending(&self) -> Vec<PendingView> {
        self.monitor
            .list_pending()
            .into_iter()
            .filter(|row| self.visible(&row.owner))
            .collect()
    }

    pub(crate) fn decision(&self, pending_id: &str) -> Option<ApprovalChoice> {
        self.question(pending_id)?;
        #[cfg(test)]
        if let Some(polls) = self.monitor.approval_polls.get() {
            // The test stops listening before it clicks.
            let _ = polls.send((pending_id.to_owned(), self.monitor.now_secs()));
        }
        self.monitor.approval_resolution(pending_id)
    }

    pub(crate) fn retire_pending(&self, ids: &[String]) {
        self.monitor.retire_pending_asks(self, ids);
    }

    pub(crate) fn cancel(&self, pending_id: &str) -> Result<(), String> {
        self.question(pending_id)
            .ok_or_else(|| format!("unknown pending request {pending_id}"))?;
        self.monitor.cancel_pending(pending_id)
    }

    pub(crate) fn withdraw_live_ask(&self, id: &str) -> Result<(), String> {
        self.question(id)
            .ok_or_else(|| format!("unknown pending request {id}"))?;
        self.monitor.withdraw_live_ask(id)
    }

    pub(crate) fn filing_owner(&self) -> RecordOwner {
        match &self.access {
            RecordAccess::Requester(owner) => owner.clone(),
            RecordAccess::Host => RecordOwner::Host("session:unscoped".into()),
        }
    }

    pub(crate) fn pending_id(&self, id: &str) -> Option<PendingView> {
        self.monitor
            .show_pending(id)
            .filter(|row| self.visible(&row.owner))
    }

    pub(crate) fn audit(&self) -> Vec<AuditFact> {
        self.monitor
            .audit_records()
            .into_iter()
            .filter(|row| self.visible(&row.actor))
            .collect()
    }

    pub(crate) fn record_refusal(&self, id: &str) {
        match &self.access {
            RecordAccess::Requester(owner) => self.monitor.audit_refusal(owner, id),
            RecordAccess::Host => self.monitor.refuse_client_resolve(id),
        }
    }

    pub(crate) fn resolve_from_socket(
        &self,
        id: &str,
        approve: bool,
    ) -> Result<NeedsYouReceipt, NeedsYouResolveError> {
        if self.question(id).is_none() {
            return Err(NeedsYouResolveError::Failed(format!(
                "unknown needs-you item {id}"
            )));
        }
        self.monitor
            .resolve_needs_you_on(id, approve, ResolveSurface::Socket, None)
    }

    pub(crate) fn question(&self, id: &str) -> Option<NeedsYouRecord> {
        self.monitor
            .get_needs_you(id)
            .filter(|row| self.visible(&row.actor))
    }

    pub(crate) fn questions(&self, open_only: bool) -> Vec<NeedsYouRecord> {
        let mut rows = if open_only {
            self.monitor.list_needs_you()
        } else {
            self.monitor.all_needs_you()
        };
        rows.retain(|row| self.visible(&row.actor));
        rows
    }

    pub(crate) fn runs(
        &self,
        session: Option<&str>,
        pane: Option<u64>,
        context: Option<u64>,
    ) -> Vec<ContinuationRecord> {
        let mut rows = self.monitor.list_continuations(session, pane, context);
        rows.retain(|row| self.visible(&row.actor));
        rows
    }

    pub(crate) fn run(&self, id: &str) -> Option<ContinuationRecord> {
        let map = self
            .monitor
            .continuations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rows = || map.values().filter(|row| self.visible(&row.actor));
        if let Some(row) = map
            .get(id)
            .filter(|row| self.visible(&row.actor))
            .or_else(|| rows().find(|row| row.needs_you_id.as_deref() == Some(id)))
        {
            return Some(row.clone());
        }
        let mut operations = rows().filter(|row| row.operation_id.as_deref() == Some(id));
        if let Some(row) = operations.next() {
            return operations.next().is_none().then(|| row.clone());
        }
        let mut correlations = rows().filter(|row| row.correlation_id.as_deref() == Some(id));
        let row = correlations.next()?;
        correlations.next().is_none().then(|| row.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunHandle {
    id: String,
    owner: RecordOwner,
}

impl ContinuationRecord {
    pub(crate) fn handle(&self) -> RunHandle {
        RunHandle {
            id: self.run_id.clone(),
            owner: self.actor.clone(),
        }
    }
}

pub struct PermissionMonitor {
    store: Arc<Mutex<GrantStore>>,
    pending: Mutex<Vec<Pending>>,
    /// Choices already applied, so a sheet and a dispatcher can both approve once.
    decision_lock: Mutex<()>,
    resolutions: Mutex<std::collections::HashMap<String, (ApprovalChoice, String)>>,
    session_id: String,
    credentials: Mutex<std::collections::HashMap<String, SessionCredential>>,
    admission: Mutex<()>,
    outstanding_tool_uses: OutstandingToolUses,
    epoch: AtomicU64,
    audit_path: Option<PathBuf>,
    /// Profile whose `<profile>/host` queue this monitor persists. `None` for
    /// an ephemeral monitor, which never touches disk.
    profile_dir: Option<PathBuf>,
    /// Most recent audit rows (see [`AUDIT_MEM_CAP`]). The sealed file is the
    /// record; this window only serves in-process readers.
    audit_mem: Mutex<std::collections::VecDeque<AuditFact>>,
    fail_audit: AtomicBool,
    /// Open and resolved items waiting on the human. One map, one resolution.
    needs_you: Mutex<BTreeMap<String, NeedsYouRecord>>,
    /// Widen requests filed by an agent, applied only when Needs you approves.
    widens: Mutex<BTreeMap<String, PendingWiden>>,
    /// Host session that filed each item. A different session means the
    /// original run is gone.
    origins: Mutex<BTreeMap<String, String>>,
    /// Outcome recorded for a resolved id, so a second resolve repeats it.
    run_outcomes: Mutex<BTreeMap<String, RunOutcome>>,
    /// Durable run / continuation records keyed by `run_id`.
    continuations: Mutex<BTreeMap<String, ContinuationRecord>>,
    /// Serializes list, expiry, resolve, permission mutations and
    /// retirement so one terminal receipt wins. Lock order (stint 1383):
    /// `needs_resolve` is taken before `decision_lock`, `needs_you` and the
    /// stores, and is never re-taken by code that can run under it:
    /// `approve_pending`, the Keychain reload and every mutation site only
    /// mark retirement due (`note_retire_due`), and `drain_retirements` uses
    /// `try_lock`. `resolve_needs_you`, `approve_pending` and `mutate_entry`
    /// drain after they release; other holders (list, question answers,
    /// withdrawals, load) do not, and the frame loop's `expire_needs_you`
    /// sweep is the backstop for anything left due.
    needs_resolve: Mutex<()>,
    /// Set where an ask or entry was removed; drained under `needs_resolve`
    /// once the mutation has settled (`drain_retirements`).
    retire_due: std::sync::atomic::AtomicBool,
    retire_trigger: Mutex<&'static str>,
    /// Items whose retirement audit failed: not retried until the set is
    /// cleared, which happens only on load or a Keychain reload, so a
    /// failing audit cannot loop on every sweep.
    retire_failed: Mutex<std::collections::BTreeSet<String>>,
    /// Whether every store retirement checks against loaded and verified.
    /// False after an integrity fault or with the seal key unreadable; every
    /// retirement path, the sweep included, checks it (stint 1383).
    retire_trusted: std::sync::atomic::AtomicBool,
    /// Folder and workspace id pairs the person denied since the host started.
    pub(super) refused_folders: Mutex<std::collections::HashSet<(PathBuf, String)>>,
    /// Painted permission-sheet buttons, so a real pointer click can find
    /// "Allow once" when the accesskit tree has not published that label.
    sheet_buttons: Mutex<Vec<SheetButton>>,
    /// Frame currently painting. `sheet_published_epoch` matches it only
    /// after this frame drew the sheet.
    sheet_open_epoch: AtomicU64,
    sheet_published_epoch: AtomicU64,
    #[cfg(test)]
    now_override: AtomicI64,
    #[cfg(test)]
    approval_polls: OnceLock<std::sync::mpsc::Sender<(String, i64)>>,
    /// Stands in for the host dying between a decision's audit row and its
    /// grant save: the decision stops there and nothing after it runs.
    #[cfg(test)]
    die_mid_decision: AtomicBool,
    /// Runs once after an audited allow could not be stored, before the row
    /// that voids it, so a test can contend for the locks at that point.
    #[cfg(test)]
    unsaved_grant_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The host token this monitor was opened with. `None` for an ephemeral
    /// monitor, which never touches disk (stint 1291).
    custody: Option<super::custody::HostProcess>,
}

#[derive(Clone)]
pub struct SessionCredential {
    pub token: String,
    pub actor_id: String,
    binding: CredentialBinding,
    ai_ledger_id: Option<&'static str>,
}

/// What a call credential authenticates as. A pane credential holds only its
/// incarnation's handle: its context and workspace are read through it at
/// each use, never copied at issue (stint 1632).
#[derive(Clone)]
enum CredentialBinding {
    Pane(std::sync::Arc<super::pane_authority::LivePaneAuthority>),
    /// A test credential naming a pane, with no grant.
    #[cfg(test)]
    Fixed { pane_id: Option<u64> },
}

impl CredentialBinding {
    fn pane_id(&self) -> Option<u64> {
        match self {
            Self::Pane(live) => Some(live.pane_id()),
            #[cfg(test)]
            Self::Fixed { pane_id, .. } => *pane_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    Missing,
    Mismatch,
    StaleCredential,
}

pub(crate) const ASSISTANT_AI_LEDGER_ID: &str = "assistant";

pub(crate) enum PiProxyAuthError {
    Unauthorized,
    Forbidden { pane_id: u64 },
}

#[derive(Debug, Clone)]
pub struct VerifiedCaller {
    pub principal: super::principal::Principal,
    pub actor_scope: ActorScope,
    pub pane_id: Option<u64>,
    pub context_id: u64,
    pub workspace_root: PathBuf,
    /// The incarnation a pane credential carries (stint 1632): the caller's
    /// grant, resolved from the credential itself. `context_id` and
    /// `workspace_root` are one snapshot of its scope.
    pub(crate) authority: Option<std::sync::Arc<super::pane_authority::LivePaneAuthority>>,
}

#[derive(Clone, Copy)]
pub struct AdmitRequest<'a> {
    pub call_id: &'a str,
    pub tool: &'a str,
    pub input_json: &'a str,
    /// Host-stamped requester. Its stored form is the binding's actor type and id.
    pub principal: &'a super::principal::Principal,
    pub actor_scope: ActorScope,
    pub trust_origin: &'a str,
    pub workspace_root: &'a Path,
    pub context_id: u64,
    pub package_id: &'a str,
    pub instance_id: u64,
    pub target_type: TargetType,
}

type OutstandingToolUses = Arc<Mutex<BTreeMap<String, String>>>;

/// The dispatch and reply permits own this lease through their approval.
/// The grant store continues to enforce the original, spent Once claim.
#[derive(Debug)]
struct OutstandingToolUse {
    uses: OutstandingToolUses,
    grant_id: String,
    use_id: String,
}

impl Drop for OutstandingToolUse {
    fn drop(&mut self) {
        let mut uses = self.uses.lock().unwrap_or_else(|e| e.into_inner());
        if uses.get(&self.grant_id) == Some(&self.use_id) {
            uses.remove(&self.grant_id);
        }
    }
}

/// The exact question the broker allowed, under the posture it was decided
/// with. A permit carries it to its effect, where [`PermissionMonitor::commit`]
/// asks it again (stint 1716).
#[derive(Clone, Debug)]
pub(crate) struct Approved {
    request: PermissionRequest,
    posture: Option<crate::broker::PermissionPosture>,
    required_grant: Option<String>,
    _outstanding_tool_use: Option<Arc<OutstandingToolUse>>,
}

impl Approved {
    /// Pin this approval to `grant_id`: it stands only while that grant does.
    pub(super) fn hold_to(&mut self, grant_id: &str) {
        self.required_grant = Some(grant_id.to_string());
    }

    /// An outside process's one-use claim of `tool`: a standing or session
    /// row never reaches here, since another process sharing the external
    /// principal could reuse it.
    pub(super) fn is_external_once_use(&self, tool: &str) -> bool {
        self.request.actor_type == ActorType::External
            && self.request.actor_id == super::principal::EXTERNAL_ID
            && self.request.target_type == TargetType::HostTool
            && self.request.target_id == tool
            && !self.request.operation_id.is_empty()
    }

    pub(super) fn is_external_secret_read(&self) -> bool {
        self.request.actor_type == ActorType::External
            && self.request.actor_id == super::principal::EXTERNAL_ID
            && self.request.target_type == TargetType::Secret
            && (self.request.target_id == "secret.get"
                || (self.request.target_id == "secret.exec"
                    && self.request.trust_origin == super::SECRET_SOCKET_ORIGIN))
            && !self.request.operation_id.is_empty()
    }
}

/// The broker's answer to one use ([`PermissionMonitor::admit_for_use`]).
pub(crate) enum UseDecision {
    /// Allowed; a once grant it rested on is already claimed for this use.
    /// `fingerprint` and `resource_id` are the binding's, for the audit.
    Allowed {
        approved: Box<Approved>,
        grant_id: String,
        fingerprint: String,
        resource_id: String,
    },
    Required {
        pending_request_id: String,
    },
    Denied,
}

pub(crate) const ASSISTANT_CROSS_CONTEXT_TOOL: &str = "assistant.context.access";

/// The broker's answer to a live plugin start ([`PermissionMonitor::begin_plugin_start`]).
pub enum PluginStartDecision<'m> {
    /// Allowed now; the admission lock is held until the guard drops.
    Allowed(std::sync::MutexGuard<'m, ()>),
    /// An ask waits in the Plexi window.
    Required { pending_request_id: String },
    /// A stored denial, or a request that cannot be decided.
    Denied,
}

pub enum Admission {
    Proceed {
        grant_id: String,
        fingerprint: String,
        resource_id: Option<String>,
    },
    Required {
        pending_request_id: String,
    },
    Denied {
        code: &'static str,
    },
}

pub(crate) struct ToolAdmission {
    pub dispatch: super::permit::ToolDispatchPermit,
    pub run: Option<RunHandle>,
    pub grant_id: String,
    pub fingerprint: String,
    pub resource_scope: ResourceScope,
    pub resource_id: Option<String>,
}

pub(crate) enum ToolRefusal {
    Required(String),
    Denied(&'static str),
    Authority(super::permit::PermitError),
}

impl From<super::permit::PermitError> for ToolRefusal {
    fn from(error: super::permit::PermitError) -> Self {
        Self::Authority(error)
    }
}

impl ApprovalChoice {
    /// A requested grant length from its wire spelling.
    pub fn parse_duration(raw: &str) -> Option<Self> {
        match raw {
            "once" => Some(Self::Once),
            "session" => Some(Self::Session),
            "always" => Some(Self::Always),
            _ => None,
        }
    }

    pub(crate) fn allowed_for(self, owner: &RecordOwner) -> bool {
        use super::principal::GrantLifetime;
        match owner.grant_lifetime() {
            GrantLifetime::Pane => self != Self::Always,
            GrantLifetime::Session => {
                !matches!(self, Self::Always | Self::AllowTool | Self::DenyAlways)
            }
            GrantLifetime::Durable => true,
        }
    }

    /// How a prompt names this grant's length.
    fn duration_label(self, owner: &RecordOwner) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Session | Self::AllowTool if owner.pane().is_some() => "until this pane closes",
            Self::Session | Self::AllowTool => "this session",
            Self::Always => "always",
            Self::Deny | Self::DenyAlways => "not allowed",
        }
    }
}

impl PermissionMonitor {
    pub(crate) fn records_for(&self, principal: &super::principal::Principal) -> Records<'_> {
        Records {
            monitor: self,
            access: RecordAccess::Requester(RecordOwner::requester(principal)),
        }
    }

    pub(crate) fn host_records(&self) -> Records<'_> {
        Records {
            monitor: self,
            access: RecordAccess::Host,
        }
    }

    /// The profile's shared monitor. Host only: a process that never ran host
    /// start (every CLI command) gets [`super::custody::NotHostProcess`].
    pub fn for_profile(dir: &Path) -> Result<Arc<Self>, super::custody::NotHostProcess> {
        let host = super::custody::host_process()?;
        let key = crate::platform::path::canonical_or_self(dir);
        if let Some(existing) = monitors()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
        {
            return Ok(existing);
        }
        // Acquire the test host-key guard before `monitors()` so a cache miss
        // never holds `monitors()` while waiting on `ExclusiveHostKey`.
        #[cfg(test)]
        let _host_key = super::host_key::TestBackendGuard::acquire_if_needed();
        let mut map = monitors().lock().unwrap_or_else(|e| e.into_inner());
        Ok(map
            .entry(key)
            .or_insert_with(|| Self::open_with(&host, dir))
            .clone())
    }

    /// Bind the profile's flight recorder to this run's session id.
    fn adopt_flight_session(&self, dir: &Path) {
        crate::host::flight_recorder::adopt_session(dir, &self.session_id);
    }

    /// Open `dir` without the process cache. A restart test uses this so a
    /// second look actually reads the files again.
    #[cfg(test)]
    pub fn open_profile(dir: &Path) -> Result<Arc<Self>, super::custody::NotHostProcess> {
        let host = super::custody::host_process()?;
        Ok(Self::open_with(&host, dir))
    }

    fn open_with(host: &super::custody::HostProcess, dir: &Path) -> Arc<Self> {
        #[cfg(test)]
        super::seal::forget_authority(dir);
        let monitor = Self::open(host, dir);
        monitor.adopt_flight_session(dir);
        Arc::new(monitor)
    }

    /// Private store. Used by tests that must not share a profile monitor.
    pub fn ephemeral() -> Arc<Self> {
        Arc::new(Self::from_arc(
            Arc::new(Mutex::new(GrantStore::default())),
            None,
            None,
            None,
        ))
    }

    fn open(host: &super::custody::HostProcess, dir: &Path) -> Self {
        // Inspect before load. Migration can rewrite grants.toml, which would
        // hide an edit made while the host was down.
        let finding = super::integrity::inspect(dir);
        if let Err(error) = super::seal::ensure_readable_mac_key(host, dir)
            .and_then(|_| super::seal::prime_authority(host, dir))
        {
            if super::host_key::is_key_unreadable(&error) {
                log::info!(
                    "permission_monitor: mac key unreadable; rotation needs keychain access ({error})"
                );
                let store = GrantStore::load_sealed(host, dir);
                let audit = dir.join("permission-audit.jsonl");
                let monitor = Self::from_arc(
                    Arc::new(Mutex::new(store)),
                    Some(audit),
                    Some(dir.to_path_buf()),
                    Some(*host),
                );
                monitor.retire_trusted.store(false, Ordering::SeqCst);
                monitor.restore_queue();
                monitor.file_keychain_needs_you();
                monitor.file_integrity_finding(finding);
                super::integrity::mark_running(dir);
                return monitor;
            }
            log::error!("permission_monitor: mac key recovery failed: {error}");
        }
        let store = GrantStore::load_sealed(host, dir);
        let mut faults = store.integrity_faults().to_vec();
        faults.extend(super::host_policy::load(host, dir));
        // The legacy WASM permissions reader may already have quarantined a
        // file. Surface the fault even after the file is gone.
        for fault in super::seal::take_integrity_faults(dir) {
            if !faults
                .iter()
                .any(|have| have.file == fault.file && have.reason == fault.reason)
            {
                faults.push(fault);
            }
        }
        let audit = dir.join("permission-audit.jsonl");
        let mut rejected_audit_reason = None;
        let history = super::seal::verified_audit(host, &audit);
        if let Err(reason) = &history {
            if super::host_key::is_key_unreadable(reason) {
                log::info!(
                    "permission_monitor: audit could not be checked because the seal key is unreadable ({reason})"
                );
            } else {
                faults.push(super::seal::IntegrityFault {
                    file: "permission-audit.jsonl".to_string(),
                    reason: reason.clone(),
                });
                rejected_audit_reason = Some(reason.clone());
            }
        }
        log::info!(
            "permission_monitor: opened profile {} audit {} integrity_faults={}",
            dir.display(),
            audit.display(),
            faults.len()
        );
        let monitor = Self::from_arc(
            Arc::new(Mutex::new(store)),
            Some(audit.clone()),
            Some(dir.to_path_buf()),
            Some(*host),
        );
        if let Ok(history) = history {
            monitor.restore_audit_window(&history);
        }
        // Restore before filing new seal faults or clearing an untrusted seal
        // state so a persist of those faults cannot replace a queue left by the
        // previous process.
        monitor.restore_queue();
        // Only against stores that loaded and verified: an empty or
        // quarantined grant store would make every item look stale.
        monitor
            .retire_trusted
            .store(faults.is_empty(), Ordering::SeqCst);
        monitor.retire_after_load("load");
        if let Some(reason) = rejected_audit_reason {
            super::seal::reject_untrusted_audit(host, &audit, &reason);
        }
        for fault in &faults {
            monitor.raise_integrity(fault);
        }
        monitor.file_integrity_finding(finding);
        monitor.file_unadopted_policy(dir);
        // A kill skips exit_host, so the next start sees clean_shutdown = false.
        super::integrity::mark_running(dir);
        monitor
    }

    /// Widenings the profile's files list that the sealed policy does not:
    /// experiments in `config.toml`, and terminal secrets in the `secrets.toml`
    /// of each approved folder. They stay off, and one Needs-you item lets a
    /// person turn them on.
    fn file_unadopted_policy(&self, dir: &Path) {
        let sealed = super::host_policy::sealed(dir);
        let mut ask = super::host_policy::PolicyAsk::default();
        match crate::config::experiments_from_path(&dir.join("config.toml")) {
            Ok(listed) => {
                ask.experiments = listed.difference(&sealed.experiments).copied().collect();
            }
            Err(error) => log::info!("host_policy: config [experiments] not read ({error})"),
        }
        for approved in self.approved_secret_folders() {
            ask.inject
                .extend(crate::workspace::secrets::unsealed_injections(
                    &approved.folder,
                    &approved.id,
                    &sealed,
                ));
        }
        if ask.is_empty() {
            return;
        }
        let wanted = ask.describe();
        log::info!("host_policy: refused {wanted}; not in the sealed policy");
        if let Some(id) = self.open_policy_item_covering(&ask) {
            log::info!("host_policy: {wanted} already asked by {id}");
            return;
        }
        match self.file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::PolicyChange,
            actor: RecordOwner::Host("host".into()),
            resource: "host_policy".to_string(),
            summary: format!(
                "Your settings files turn on {wanted}, which you have not approved. They stay off until you approve."
            ),
            expires_at: None,
            run_tag: Some(ask.tag()),
        }) {
            Ok(id) => log::info!("host_policy: filed {id} for {wanted}"),
            Err(error) => log::error!("host_policy: could not file settings item: {error}"),
        }
    }

    /// Turn an experiment on or off for a socket caller. Off narrows and is
    /// sealed at once. On files a Needs-you item a desktop click approves.
    pub fn request_experiment(
        &self,
        feature: crate::release::ReleaseFeature,
        enable: bool,
        actor: RecordOwner,
    ) -> PolicyRequest {
        if !enable {
            return self.narrow_policy(
                &format!("experiment {}", feature.key()),
                |sealed| {
                    sealed.experiments.remove(&feature);
                },
                |ask| ask.experiments.contains(&feature),
            );
        }
        let Some(dir) = self.profile_dir.as_deref() else {
            return PolicyRequest::Failed("no permission profile".to_string());
        };
        if super::host_policy::enabled(dir, feature) {
            return PolicyRequest::Applied;
        }
        let ask = super::host_policy::PolicyAsk {
            experiments: BTreeSet::from([feature]),
            ..Default::default()
        };
        self.file_policy_ask(ask, actor)
    }

    /// Turn a terminal secret on or off for an approved folder. Off narrows
    /// and is sealed at once. On is sealed at once from a desktop click, and
    /// from any other surface files a Needs-you item a desktop click approves.
    pub(crate) fn request_injection(
        &self,
        row: super::host_policy::Injection,
        enable: bool,
        surface: ResolveSurface,
        actor: RecordOwner,
    ) -> PolicyRequest {
        let what = format!("terminal secret {} for {}", row.name, row.folder.display());
        if !enable {
            let slot = row.clone();
            return self.narrow_policy(
                &what,
                |sealed| sealed.drop_injection(&slot.workspace_id, &slot.folder, &slot.name),
                |ask| {
                    ask.inject.iter().any(|asked| {
                        (&asked.workspace_id, &asked.folder, &asked.name)
                            == (&row.workspace_id, &row.folder, &row.name)
                    })
                },
            );
        }
        let Some(dir) = self.profile_dir.clone() else {
            return PolicyRequest::Failed("no permission profile".to_string());
        };
        if super::host_policy::sealed(&dir).injection(&row.workspace_id, &row.folder, &row.name)
            == Some(&row)
        {
            return PolicyRequest::Applied;
        }
        if surface == ResolveSurface::Desktop {
            let _resolve = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
            return match self.custody().and_then(|host| {
                super::host_policy::apply(&host, &dir, |sealed| sealed.allow_injection(row))
            }) {
                Ok(()) => {
                    log::info!("host_policy: desktop click sealed {what}");
                    PolicyRequest::Applied
                }
                Err(error) => PolicyRequest::Failed(error),
            };
        }
        log::info!("host_policy: refused {what} from {actor:?}; needs a desktop approval");
        let ask = super::host_policy::PolicyAsk {
            inject: BTreeSet::from([row]),
            ..Default::default()
        };
        self.file_policy_ask(ask, actor)
    }

    /// Seal a narrowing at once and retire the open requests it overtakes.
    fn narrow_policy(
        &self,
        what: &str,
        change: impl FnOnce(&mut super::host_policy::Sealed),
        overtaken: impl Fn(&super::host_policy::PolicyAsk) -> bool,
    ) -> PolicyRequest {
        let Some(dir) = self.profile_dir.clone() else {
            return PolicyRequest::Failed("no permission profile".to_string());
        };
        // Under the resolve lock so no approval of a stale item interleaves.
        let _resolve = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = self
            .custody()
            .and_then(|host| super::host_policy::apply(&host, &dir, change))
        {
            return PolicyRequest::Failed(error);
        }
        // A request filed before this narrowing no longer stands.
        let stale: Vec<String> = self
            .open_policy_items()
            .into_iter()
            .filter(|(_, ask)| overtaken(ask))
            .map(|(id, _)| id)
            .collect();
        if !stale.is_empty() {
            log::info!("host_policy: turning off {what} retires requests {stale:?}");
            self.retire_approvals_locked(stale, "policy_narrowed");
        }
        PolicyRequest::Applied
    }

    /// File `ask` as a Needs-you item, or reuse an open one that covers it.
    fn file_policy_ask(
        &self,
        ask: super::host_policy::PolicyAsk,
        actor: RecordOwner,
    ) -> PolicyRequest {
        let wanted = ask.describe();
        if let Some(id) = self.open_policy_item_covering(&ask) {
            log::info!("host_policy: {wanted} reuses needs_you={id}");
            return PolicyRequest::NeedsYou(id);
        }
        match self.file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::PolicyChange,
            actor: actor.clone(),
            resource: "host_policy".to_string(),
            summary: format!(
                "{} asks to turn on {wanted}. A request cannot turn it on by itself.",
                actor.label()
            ),
            expires_at: None,
            run_tag: Some(ask.tag()),
        }) {
            Ok(id) => {
                log::info!("host_policy: {wanted} filed needs_you={id} actor={actor:?}");
                PolicyRequest::NeedsYou(id)
            }
            Err(error) => PolicyRequest::Failed(error),
        }
    }

    /// Open policy requests with what each one asks for.
    fn open_policy_items(&self) -> Vec<(String, super::host_policy::PolicyAsk)> {
        self.needs_you
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|row| row.resolution.is_none() && row.kind == NeedsYouKind::PolicyChange)
            .filter_map(|row| {
                let ask = super::host_policy::PolicyAsk::parse_tag(row.run_tag.as_deref()?)?;
                Some((row.id.clone(), ask))
            })
            .collect()
    }

    /// An open policy request that already asks for all of `wanted`.
    fn open_policy_item_covering(&self, wanted: &super::host_policy::PolicyAsk) -> Option<String> {
        self.open_policy_items()
            .into_iter()
            .find(|(_, ask)| ask.covers(wanted))
            .map(|(id, _)| id)
    }

    fn file_integrity_finding(&self, finding: Option<super::integrity::IntegrityFinding>) {
        let Some(finding) = finding else {
            return;
        };
        if let Err(error) = self.file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::Integrity,
            actor: RecordOwner::Host("host".into()),
            resource: "permission-profile".to_string(),
            summary: finding.summary,
            expires_at: None,
            run_tag: Some("permission-integrity".to_string()),
        }) {
            log::error!("integrity: could not file needs-you item: {error}");
        }
    }

    fn file_keychain_needs_you(&self) {
        if let Err(error) = self.file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::Keychain,
            actor: RecordOwner::Host("host".into()),
            resource: "permission-mac".to_string(),
            summary: KEYCHAIN_ACCESS_SUMMARY.to_string(),
            expires_at: None,
            run_tag: Some("keychain:permission-mac".to_string()),
        }) {
            log::error!("permission_seal: could not file keychain access alert: {error}");
            return;
        }
        log::info!(
            "permission_seal: filed keychain access needs-you; grants left unloaded until access is granted"
        );
    }

    /// Read the MAC key with prompts allowed, then load grants and check the seal.
    ///
    /// A read that still fails rotates the key and reseals. A readable key with
    /// a bad MAC quarantines, the same as startup. Grants are loaded either way.
    fn reload_after_keychain_prompt(&self) -> Result<(), String> {
        let Some(dir) = self.profile_dir.clone().or_else(|| {
            self.audit_path
                .as_ref()
                .and_then(|path| path.parent())
                .map(|path| path.to_path_buf())
        }) else {
            return Err("permission profile directory is unknown".to_string());
        };
        let host = self.custody()?;
        super::host_key::with_keychain_interaction(|| {
            super::seal::retry_authority_read(&dir)?;
            match super::seal::existing_mac_key(&host, &dir) {
                Ok(Some(_)) => {
                    log::info!("permission_seal: interactive mac key read succeeded");
                }
                Ok(None) => {
                    super::seal::mac_key_bytes(&host, &dir)?;
                    log::info!("permission_seal: created permission mac key after keychain prompt");
                }
                Err(error) if super::host_key::is_key_unreadable(&error) => {
                    log::info!(
                        "permission_seal: interactive mac key read still failed; rotating ({error})"
                    );
                    super::seal::rotate_unreadable_mac_key(&host, &dir)?;
                    super::seal::reset_unverified_profile(&host, &dir)?;
                }
                Err(error) => return Err(error),
            }
            super::seal::prime_authority(&host, &dir)?;
            self.restore_queue();
            let loaded = GrantStore::load_sealed(&host, &dir);
            let mut faults = loaded.integrity_faults().to_vec();
            faults.extend(super::host_policy::load(&host, &dir));
            for fault in super::seal::take_integrity_faults(&dir) {
                if !faults
                    .iter()
                    .any(|have| have.file == fault.file && have.reason == fault.reason)
                {
                    faults.push(fault);
                }
            }
            {
                // A permit's commit must not straddle the reset.
                let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
                let mut store = self.store();
                store.replace_loaded(loaded);
                // The key was just read: the first chance to seal what is owed.
                if store.unsaved {
                    if let Err(error) = store.try_save() {
                        log::error!(
                            "permission_seal: a narrowing kept across the reload is still not saved: {error}"
                        );
                    }
                }
            }
            for fault in &faults {
                self.raise_integrity(fault);
            }
            let audit = dir.join("permission-audit.jsonl");
            let mut trusted = faults.is_empty();
            match super::seal::verified_audit(&host, &audit) {
                Ok(history) => self.restore_audit_window(&history),
                Err(reason) => {
                    if super::host_key::is_key_unreadable(&reason) {
                        return Err(reason);
                    }
                    trusted = false;
                    super::seal::reject_untrusted_audit(&host, &audit, &reason);
                    self.raise_integrity(&super::seal::IntegrityFault {
                        file: "permission-audit.jsonl".to_string(),
                        reason,
                    });
                }
            }
            // The queue was restored before the grants loaded; retire only
            // now that the grant store is the real, verified one. This runs
            // inside the Keychain item's resolution, which holds
            // `needs_resolve`, so it is drained when that resolution ends.
            self.retire_after_reload(trusted);
            Ok(())
        })
    }

    fn dismiss_without_audit(&self, id: &str, resolution: NeedsYouResolution) {
        if let Some(row) = self
            .needs_you
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_mut(id)
        {
            row.resolution = Some(resolution);
        }
        log::info!("needs_you: dismissed {id} without an audit row");
    }

    pub(super) fn raise_integrity(&self, fault: &super::seal::IntegrityFault) {
        let summary = format!(
            "{} failed integrity ({}). Stored permission decisions in that file were ignored.",
            fault.file, fault.reason
        );
        if let Err(error) = self.file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::Integrity,
            actor: RecordOwner::Host("host".into()),
            resource: fault.file.clone(),
            summary,
            expires_at: None,
            run_tag: Some(format!("integrity:{}", fault.file)),
        }) {
            log::error!("permission_seal: could not file integrity alert: {error}");
        }
        let fact = AuditFact {
            kind: "integrity".to_string(),
            actor: RecordOwner::Host("host".into()),
            call_id: String::new(),
            grant_id: String::new(),
            resource_id: fault.file.clone(),
            args_fingerprint: String::new(),
            operation_id: String::new(),
            decision: fault.reason.clone(),
            revision_before: String::new(),
            revision_after: String::new(),
        };
        if let Some(path) = &self.audit_path {
            let appended = match self.custody() {
                Ok(host) => super::seal::append_audit(&host, path, &fact),
                Err(error) => Err(super::seal::SealError::Io(error)),
            };
            match appended {
                Ok(()) => {
                    super::integrity::note_saved_file(path);
                    self.remember_audit(fact);
                    log::info!(
                        "permission_seal: audited integrity fault {} ({})",
                        fault.file, fault.reason
                    );
                }
                Err(error) => log::error!(
                    "permission_seal: integrity needs-you stands; audit row was not written: {error}"
                ),
            }
        }
    }

    fn from_arc(
        store: Arc<Mutex<GrantStore>>,
        audit_path: Option<PathBuf>,
        profile_dir: Option<PathBuf>,
        custody: Option<super::custody::HostProcess>,
    ) -> Self {
        let session_id = format!("sess-{}", uuid::Uuid::new_v4());
        log::info!("permission_monitor: session {session_id} started");
        Self {
            store,
            pending: Mutex::new(Vec::new()),
            decision_lock: Mutex::new(()),
            resolutions: Mutex::new(std::collections::HashMap::new()),
            session_id,
            credentials: Mutex::new(std::collections::HashMap::new()),
            admission: Mutex::new(()),
            outstanding_tool_uses: Default::default(),
            epoch: AtomicU64::new(1),
            audit_path,
            profile_dir,
            audit_mem: Mutex::new(std::collections::VecDeque::new()),
            fail_audit: AtomicBool::new(false),
            needs_you: Mutex::new(BTreeMap::new()),
            widens: Mutex::new(BTreeMap::new()),
            origins: Mutex::new(BTreeMap::new()),
            run_outcomes: Mutex::new(BTreeMap::new()),
            continuations: Mutex::new(BTreeMap::new()),
            needs_resolve: Mutex::new(()),
            retire_due: std::sync::atomic::AtomicBool::new(false),
            retire_trigger: Mutex::new(""),
            retire_failed: Mutex::new(std::collections::BTreeSet::new()),
            retire_trusted: std::sync::atomic::AtomicBool::new(true),
            refused_folders: Default::default(),
            sheet_buttons: Mutex::new(Vec::new()),
            sheet_open_epoch: AtomicU64::new(0),
            sheet_published_epoch: AtomicU64::new(0),
            #[cfg(test)]
            now_override: AtomicI64::new(0),
            #[cfg(test)]
            approval_polls: OnceLock::new(),
            #[cfg(test)]
            die_mid_decision: AtomicBool::new(false),
            #[cfg(test)]
            unsaved_grant_hook: Mutex::new(None),
            custody,
        }
    }

    /// The host token for a disk-backed monitor. Only [`Self::open`] sets it.
    fn custody(&self) -> Result<super::custody::HostProcess, String> {
        self.custody
            .ok_or_else(|| super::custody::NotHostProcess.to_string())
    }

    /// True when a previous host left a queue file. A frame uses this so it
    /// does not open a profile store when nothing is waiting.
    pub fn has_persisted_queue(dir: &Path) -> bool {
        super::needs_you_store::queue_file_exists(dir)
    }

    /// Drop the process cache and open `dir` again. Tests use this as a restart.
    #[cfg(test)]
    pub fn reload_for_test(dir: &Path) -> Arc<Self> {
        let key = crate::platform::path::canonical_or_self(dir);
        monitors()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&key);
        Self::for_profile(dir).expect("tests run as the host")
    }

    /// Apply the seal reset and reload this monitor as recovery does.
    #[cfg(test)]
    pub(crate) fn reset_grants_for_test(&self) -> Result<(), String> {
        let dir = self.profile_dir().expect("disk-backed test monitor");
        let host = self.custody()?;
        super::seal::reset_unverified_profile(&host, dir)?;
        self.store()
            .replace_loaded(GrantStore::load_sealed(&host, dir));
        Ok(())
    }

    /// The process-cached monitor for `dir`, if something in this process has
    /// already opened it. Painting and expiry use this so a frame never creates
    /// a profile store just to discover that nothing is waiting.
    pub fn loaded(dir: &Path) -> Option<Arc<Self>> {
        let key = crate::platform::path::canonical_or_self(dir);
        monitors()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
    }

    pub(super) fn store(&self) -> std::sync::MutexGuard<'_, GrantStore> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn grant_store(&self) -> impl std::ops::Deref<Target = GrantStore> + '_ {
        self.store()
    }

    /// Explain the policy for a prospective use in this monitor's session.
    /// Inspection leaves expiry cleanup, prompts, claims and permits to admission.
    pub(crate) fn inspect(
        &self,
        mut request: PermissionRequest,
        posture: Option<&super::PermissionPosture>,
    ) -> PermissionInspection {
        if request
            .workspace_root
            .as_ref()
            .is_none_or(|workspace| workspace.as_os_str().is_empty())
        {
            return PermissionInspection {
                decision: Decision::Deny,
                reason: InspectionReason::MissingWorkspace,
                expires_at: None,
            };
        }
        request.session_id = Some(self.session_id.clone());
        request.operation_id.clear();
        self.store().inspect_at(&request, posture, self.now_secs())
    }

    /// Find exact stream targets with an applicable allow row. The caller
    /// must still admit the subscription, including any applicable blocks.
    pub(crate) fn inspect_subscription_targets(
        &self,
        principal: &Principal,
        actor_scope: ActorScope,
        workspace: &Path,
    ) -> Vec<String> {
        let now = self.now_secs();
        let workspace = crate::platform::path::canonical_or_self(workspace);
        self.store()
            .records()
            .iter()
            .filter(|row| {
                row.actor.kind() == principal.actor_type()
                    && row.actor.id() == principal.actor_id()
                    && row.workspace_root.as_deref() == Some(workspace.as_path())
                    && row.target_type == TargetType::PluginEventStream
                    && row.decision == Decision::Allow
                    && !row.target_id.starts_with("publish:")
                    && !row.consumed
                    && row.duration_admissible()
            })
            .filter_map(|row| {
                let binding = ExactBinding::event_stream(
                    principal,
                    actor_scope,
                    &row.target_id,
                    &workspace,
                    Some(self.session_id.clone()),
                );
                row.matches(&PermissionRequest::exact(&binding), now)
                    .then(|| row.target_id.clone())
            })
            .collect()
    }

    /// Project the live standing decisions a principal can delegate in this
    /// workspace and run. A Once grant cannot become a child's grant.
    pub(crate) fn inspect_delegation_ceiling(
        &self,
        workspace: &Path,
        principal: &Principal,
        requester: Option<&PanePrincipal>,
        run: Option<&str>,
    ) -> Vec<CeilingRow> {
        let now = self.now_secs();
        self.store()
            .records()
            .iter()
            .filter(|rec| {
                if rec.actor.principal().is_none()
                    || matches!(
                        rec.run_requester_pane,
                        Some(super::RunRequester::LegacyNumber(_))
                    )
                    || rec.consumed
                    || rec.duration == GrantDuration::Once
                    || rec.target_id.is_empty()
                    || !rec.duration_admissible()
                    || rec.expires_at.is_some_and(|expiry| now >= expiry)
                    || rec.workspace_root.as_deref() != Some(workspace)
                    || (rec.duration == GrantDuration::Session
                        && rec.session_id.as_deref() != Some(self.session_id()))
                {
                    return false;
                }
                if let Some(bound) = rec.bound_run() {
                    if Some(bound) != run {
                        return false;
                    }
                    if let Some(super::RunRequester::Pane(owner)) = &rec.run_requester_pane {
                        if requester != Some(owner) {
                            return false;
                        }
                        if matches!(principal, Principal::Pane(_)) {
                            return true;
                        }
                    }
                }
                rec.actor.kind() == principal.actor_type() && rec.actor.id() == principal.actor_id()
            })
            .map(|rec| CeilingRow {
                tool: rec.target_id.clone(),
                decision: rec.decision,
                duration: rec.duration,
                expires_at: rec.expires_at,
                bound_run: rec.bound_run().map(str::to_string),
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn seed_grants_for_test(
        &self,
        seed: impl IntoIterator<Item = GrantRecord>,
        mode: TestGrantSeed,
    ) {
        let mut store = self.store();
        match mode {
            TestGrantSeed::ReplaceLive => *store.records_mut() = seed.into_iter().collect(),
            TestGrantSeed::Live | TestGrantSeed::Seal => {
                for record in seed {
                    store.record(record);
                }
                if matches!(mode, TestGrantSeed::Seal) {
                    store.try_save().expect("seal test grant fixture");
                }
            }
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Profile directory this monitor persists to; `None` for an ephemeral one.
    pub fn profile_dir(&self) -> Option<&Path> {
        self.profile_dir.as_deref()
    }

    /// The host-sealed policy of this monitor's profile. An ephemeral monitor
    /// has none: no experiment is on and nothing is injected.
    pub(crate) fn sealed_policy(&self) -> super::host_policy::Sealed {
        self.profile_dir
            .as_deref()
            .map(super::host_policy::sealed)
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn fail_audit(&self, fail: bool) {
        self.fail_audit.store(fail, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn die_mid_decision(&self, die: bool) {
        self.die_mid_decision.store(die, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn hold_admission(&self) -> std::sync::MutexGuard<'_, ()> {
        self.admission.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn admit(&self, req: AdmitRequest<'_>) -> Admission {
        self.admit_with_posture(req, None)
    }

    /// Admit a request with the immutable posture captured when its agent pane
    /// was spawned. The caller supplies no posture for human and plugin requests.
    pub fn admit_with_posture(
        &self,
        req: AdmitRequest<'_>,
        posture: Option<&crate::broker::PermissionPosture>,
    ) -> Admission {
        self.admit_inner(req, posture, None, None)
    }

    /// Admit a request whose approval shows `ask`, built by the filer from
    /// the values it binds (stint 2038).
    pub(super) fn admit_asked(&self, req: AdmitRequest<'_>, ask: &super::ask::Ask) -> Admission {
        self.admit_inner(req, None, Some(ask), None)
    }

    /// Admit one typed CLI operation. `ask` names the program, its exact
    /// argv and what it declares; the binding covers each of them.
    pub fn admit_cli_operation(&self, req: AdmitRequest<'_>, ask: &super::ask::Ask) -> Admission {
        debug_assert!(req.tool.starts_with(CLI_OPERATION_TOOL_PREFIX));
        debug_assert!(req.target_type == TargetType::CliOperation);
        self.admit_inner(req, None, Some(ask), None)
    }

    /// Decide a plugin consent capability (stint 1489) as [`Self::admit`]
    /// does: nothing is claimed.
    #[cfg(test)]
    pub fn admit_plugin_capability(
        &self,
        req: AdmitRequest<'_>,
        ask: &super::ask::Ask,
    ) -> Admission {
        debug_assert!(req.principal.actor_type() == ActorType::Plugin);
        debug_assert!(req.target_type == TargetType::Capability);
        self.admit_inner(req, None, Some(ask), None)
    }

    /// [`Self::admit_for_use`] for one use of a plugin consent capability
    /// (stint 1238).
    pub(crate) fn admit_plugin_use(
        &self,
        req: AdmitRequest<'_>,
        ask: &super::ask::Ask,
    ) -> UseDecision {
        debug_assert!(req.principal.actor_type() == ActorType::Plugin);
        debug_assert!(req.target_type == TargetType::Capability);
        self.admit_asked_use(req, None, ask)
    }

    /// Claim one use through the normal pending decision flow, showing the
    /// filer's typed `ask`.
    pub(crate) fn admit_asked_use(
        &self,
        req: AdmitRequest<'_>,
        posture: Option<&crate::broker::PermissionPosture>,
        ask: &super::ask::Ask,
    ) -> UseDecision {
        self.admit_use(req, posture, Some(ask), None)
    }

    /// [`Self::admit_plugin_use`] for a pane with no room to wait on another
    /// ask: `None` when a person would have to be asked, and nothing is filed.
    pub(crate) fn admit_plugin_use_unasked(&self, req: AdmitRequest<'_>) -> Option<UseDecision> {
        debug_assert!(req.principal.actor_type() == ActorType::Plugin);
        debug_assert!(req.target_type == TargetType::Capability);
        let Ok(fingerprint) = fingerprint_args(req.input_json) else {
            return Some(UseDecision::Denied);
        };
        let binding = self.exact_binding(&req, fingerprint);
        match self.claim_use(PermissionRequest::exact(&binding), None, None) {
            Ok(allowed) => Some(allowed),
            Err(Decision::Deny) => {
                self.note_denial(
                    &binding.owner(),
                    &binding.call_id,
                    binding.resource_id.as_deref().unwrap_or(""),
                    &binding.operation_id,
                    "deny",
                );
                Some(UseDecision::Denied)
            }
            Err(_) => None,
        }
    }

    /// Decide one use under the admission lock and claim a once grant it rests
    /// on. Files nothing.
    fn claim_use(
        &self,
        request: PermissionRequest,
        posture: Option<&crate::broker::PermissionPosture>,
        before_claim: Option<&dyn Fn() -> bool>,
    ) -> Result<UseDecision, Decision> {
        let mut claimed = self.admit_locked(vec![request], posture, None, before_claim, false)?;
        let (approved, grant_id) = claimed.remove(0);
        Ok(UseDecision::Allowed {
            fingerprint: approved.request.args_fingerprint.clone(),
            resource_id: approved.request.resource_id.clone().unwrap_or_default(),
            approved: Box::new(approved),
            grant_id,
        })
    }

    /// Decide one use and, on allow, claim a once grant it rests on for one
    /// fresh use id, under the admission lock every revoke takes. An ask is
    /// filed as [`Self::admit`] files it.
    pub(crate) fn admit_for_use(
        &self,
        req: AdmitRequest<'_>,
        posture: Option<&crate::broker::PermissionPosture>,
    ) -> UseDecision {
        self.admit_for_use_if(req, posture, None)
    }

    /// A continuation rechecks the exact request under the claim lock. It
    /// never files a replacement card if the witnessed grant was revoked.
    pub(crate) fn admit_for_use_if(
        &self,
        req: AdmitRequest<'_>,
        posture: Option<&crate::broker::PermissionPosture>,
        before_claim: Option<&dyn Fn() -> bool>,
    ) -> UseDecision {
        self.admit_use(req, posture, None, before_claim)
    }

    fn admit_use(
        &self,
        req: AdmitRequest<'_>,
        posture: Option<&crate::broker::PermissionPosture>,
        ask: Option<&super::ask::Ask>,
        before_claim: Option<&dyn Fn() -> bool>,
    ) -> UseDecision {
        let Ok(fingerprint) = fingerprint_args(req.input_json) else {
            return UseDecision::Denied;
        };
        if req.workspace_root.as_os_str().is_empty() {
            return UseDecision::Denied;
        }
        let request = PermissionRequest::exact(&self.exact_binding(&req, fingerprint));
        // Two rounds at most: an allow can land between releasing the lock
        // and filing the ask, and then the second round finds it.
        for _ in 0..2 {
            // A deny or an ask goes through the ordinary admission below,
            // which records the denial or files the ask.
            if let Ok(allowed) = self.claim_use(request.clone(), posture, before_claim) {
                return allowed;
            }
            if before_claim.is_some() {
                return UseDecision::Denied;
            }
            match self.admit_inner(req, posture, ask, None) {
                Admission::Required { pending_request_id } => {
                    return UseDecision::Required { pending_request_id }
                }
                Admission::Denied { .. } => return UseDecision::Denied,
                Admission::Proceed { .. } => continue,
            }
        }
        UseDecision::Denied
    }

    /// Admit one tool call for dispatch. Client operation IDs still correlate
    /// its audit and approval records. Only a broker-generated use ID can
    /// match a spent Once row at the dispatch or reply boundary.
    pub(crate) fn admit_tool(
        self: &Arc<Self>,
        req: &AdmitRequest<'_>,
        subject: &super::permit::ToolSubject,
    ) -> Result<ToolAdmission, ToolRefusal> {
        if !matches!(req.target_type, TargetType::PluginConnector | TargetType::HostTool)
            || req.workspace_root.as_os_str().is_empty()
        {
            return Err(ToolRefusal::Denied("permission_denied"));
        }
        let fingerprint = fingerprint_args(req.input_json)
            .map_err(|_| ToolRefusal::Denied("invalid_argument"))?;
        let binding = self.exact_binding(req, fingerprint);
        let mut question = PermissionRequest::exact(&binding);
        question.operation_id.clear();
        let posture = subject.posture(req)?;
        let current = || subject.posture(req).is_ok();
        self.expire_soft_grants();
        for _ in 0..2 {
            match self.admit_locked(vec![question.clone()], posture, None, Some(&current), true) {
                Ok(mut claimed) => {
                    let (mut approved, grant_id) = claimed.remove(0);
                    approved.required_grant = Some(grant_id.clone());
                    let dispatch = super::permit::ToolDispatchPermit::mint(
                        self.clone(), subject, req, approved,
                    )?;
                    let run = self.admitted_run(&binding, &grant_id);
                    return Ok(ToolAdmission {
                        dispatch,
                        run,
                        grant_id,
                        fingerprint: binding.args_fingerprint,
                        resource_scope: binding.resource_scope,
                        resource_id: binding.resource_id,
                    });
                }
                Err(_) => {
                    subject.posture(req)?;
                }
            }
            match self.admit_with_posture(*req, posture) {
                Admission::Required { pending_request_id } => {
                    return Err(ToolRefusal::Required(pending_request_id));
                }
                Admission::Denied { code } => return Err(ToolRefusal::Denied(code)),
                Admission::Proceed { .. } => continue,
            }
        }
        Err(ToolRefusal::Denied("permission_denied"))
    }

    /// Decide every question of one effect together under the admission
    /// lock. When all allow, each once grant one rests on (with no standing
    /// row covering it) is claimed for one fresh use id; otherwise the
    /// strictest decision is returned and nothing is claimed or filed.
    pub(crate) fn admit_questions(
        &self,
        requests: Vec<PermissionRequest>,
        posture: Option<&crate::broker::PermissionPosture>,
    ) -> Result<Vec<(Approved, String)>, Decision> {
        self.admit_locked(requests, posture, None, None, false)
    }

    /// [`Self::admit_questions`] after a person allowed this one use: under
    /// the same lock, a once row (from `once_row`) is created only for each
    /// question nothing allows yet, already claimed for this use, so no row
    /// is left for a later registration to claim silently.
    pub(crate) fn admit_questions_allowed_once(
        &self,
        requests: Vec<PermissionRequest>,
        posture: Option<&crate::broker::PermissionPosture>,
        once_row: &dyn Fn(&PermissionRequest) -> GrantRecord,
    ) -> Result<Vec<(Approved, String)>, Decision> {
        self.admit_locked(requests, posture, Some(once_row), None, false)
    }

    fn admit_locked(
        &self,
        mut requests: Vec<PermissionRequest>,
        posture: Option<&crate::broker::PermissionPosture>,
        once_row: Option<&dyn Fn(&PermissionRequest) -> GrantRecord>,
        before_claim: Option<&dyn Fn() -> bool>,
        track_tool_use: bool,
    ) -> Result<Vec<(Approved, String)>, Decision> {
        let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.now_secs();
        let mut store = self.store();
        let use_id = format!("use-{}", uuid::Uuid::new_v4());
        if let Some(once_row) = once_row {
            for request in requests.iter_mut() {
                if store.evaluate_at(request, posture, now) == Decision::Ask {
                    let mut row = once_row(request);
                    row.consumed = true;
                    row.bound_operation_id = Some(use_id.clone());
                    log::info!(
                        "permission_monitor: once-grant {} claimed for {use_id} at consent",
                        row.grant_id
                    );
                    store.record(row);
                    request.operation_id = use_id.clone();
                }
            }
        }
        let strictest = requests
            .iter()
            .map(|request| store.evaluate_at(request, posture, now))
            .fold(Decision::Allow, |worst, next| match (worst, next) {
                (Decision::Deny, _) | (_, Decision::Deny) => Decision::Deny,
                (Decision::Ask, _) | (_, Decision::Ask) => Decision::Ask,
                _ => Decision::Allow,
            });
        if strictest != Decision::Allow {
            return Err(strictest);
        }
        // Both the admission and store locks are held. A live invocation's
        // successful owner/deadline check here linearizes effect start with
        // the Once claim below. No revoke or competing claim can interleave.
        if before_claim.is_some_and(|current| !current()) {
            return Err(Decision::Deny);
        }
        Ok(requests
            .into_iter()
            .map(|mut request| {
                // Spend this secret call's reserved click even if a sibling acquired
                // a standing grant while the call was waiting.
                let claim_once = request
                    .target_type
                    .is_live_secret(&request.target_id, &request.trust_origin)
                    || store.decide_at_commit(&request, posture, now) != Decision::Allow;
                let claim = claim_once
                    .then(|| store.claim_once(&request, now, &use_id))
                    .flatten();
                let outstanding_tool_use = claim.as_ref().filter(|_| track_tool_use).map(|id| {
                    let uses = &self.outstanding_tool_uses;
                    uses.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(id.clone(), use_id.clone());
                    Arc::new(OutstandingToolUse {
                        uses: Arc::clone(uses),
                        grant_id: id.clone(),
                        use_id: use_id.clone(),
                    })
                });
                let grant_id = if let Some(id) = claim {
                    request.operation_id = use_id.clone();
                    id
                } else {
                    store
                        .records()
                        .iter()
                        .find(|r| {
                            r.decision == Decision::Allow
                                && r.duration_admissible()
                                && (r.duration != GrantDuration::Once || r.consumed)
                                && r.matches(&request, now)
                        })
                        .map(|r| r.grant_id.clone())
                        .unwrap_or_default()
                };
                let approved = Approved {
                    request,
                    posture: posture.cloned(),
                    required_grant: None,
                    _outstanding_tool_use: outstanding_tool_use,
                };
                (approved, grant_id)
            })
            .collect())
    }

    /// Ask an approved question again at its effect. Standing rows or this
    /// use's own claim must still allow it; it never prompts or files a
    /// request. The returned guard holds off revoke and reset until the
    /// caller has handed the effect over: keep it out of blocking waits.
    pub(crate) fn commit(
        &self,
        approved: &Approved,
    ) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        let guard = self.lock_admission();
        self.check_approved(approved, &guard)?;
        Ok(guard)
    }

    pub(super) fn lock_admission(&self) -> std::sync::MutexGuard<'_, ()> {
        self.admission.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn check_approved(
        &self,
        approved: &Approved,
        _guard: &std::sync::MutexGuard<'_, ()>,
    ) -> Result<(), String> {
        let now = self.now_secs();
        let request = &approved.request;
        let store = self.store();
        let decision = store.decide_at_commit(request, approved.posture.as_ref(), now);
        if decision != Decision::Allow {
            return Err(format!(
                "{} on {} is no longer allowed ({})",
                request.actor_id,
                request.target_id,
                decision.as_str()
            ));
        }
        if let Some(grant_id) = &approved.required_grant {
            if !store.records().iter().any(|r| {
                &r.grant_id == grant_id
                    && r.decision == Decision::Allow
                    && r.duration_admissible()
                    && (r.duration != GrantDuration::Once || r.consumed)
                    && r.matches(request, now)
            }) {
                return Err(format!("The grant for {} is no longer current.", request.target_id));
            }
        }
        Ok(())
    }

    /// Decide a live plugin start (stint 1398). When the stored decision
    /// allows it, the admission lock is returned held: every revoke takes the
    /// same lock, so none lands between this evaluation and the start the
    /// caller commits while holding the guard. Otherwise the lock is released
    /// before the ask is filed (filing audits and must not run under it).
    pub fn begin_plugin_start(
        &self,
        req: AdmitRequest<'_>,
        ask: &super::ask::Ask,
    ) -> PluginStartDecision<'_> {
        debug_assert!(req.target_type == TargetType::Package);
        let Ok(fingerprint) = fingerprint_args(req.input_json) else {
            return PluginStartDecision::Denied;
        };
        if req.workspace_root.as_os_str().is_empty() {
            return PluginStartDecision::Denied;
        }
        let binding = self.exact_binding(&req, fingerprint);
        let request = PermissionRequest::exact(&binding);
        // Two rounds at most: an allow can land between releasing the lock
        // and filing the ask, and then the second round finds it.
        for _ in 0..2 {
            let guard = self.admission.lock().unwrap_or_else(|e| e.into_inner());
            let now = self.now_secs();
            match self.store().evaluate_at(&request, None, now) {
                Decision::Allow => return PluginStartDecision::Allowed(guard),
                Decision::Deny => return PluginStartDecision::Denied,
                Decision::Ask => drop(guard),
            }
            match self.admit_inner(
                AdmitRequest {
                    call_id: req.call_id,
                    tool: req.tool,
                    input_json: req.input_json,
                    principal: req.principal,
                    actor_scope: req.actor_scope,
                    trust_origin: req.trust_origin,
                    workspace_root: req.workspace_root,
                    context_id: req.context_id,
                    package_id: req.package_id,
                    instance_id: req.instance_id,
                    target_type: req.target_type,
                },
                None,
                Some(ask),
                None,
            ) {
                Admission::Required { pending_request_id } => {
                    return PluginStartDecision::Required { pending_request_id }
                }
                Admission::Denied { .. } => return PluginStartDecision::Denied,
                Admission::Proceed { .. } => continue,
            }
        }
        PluginStartDecision::Denied
    }

    /// The exact binding a request is decided on.
    pub(super) fn exact_binding(&self, req: &AdmitRequest<'_>, fingerprint: String) -> ExactBinding {
        let (resource_scope, resource_id) = resource_of(req.tool, req.input_json);
        ExactBinding {
            agent_run: None,
            actor: req.principal.clone().into(),
            actor_scope: req.actor_scope,
            trust_origin: req.trust_origin.to_string(),
            workspace_root: req.workspace_root.to_path_buf(),
            target_type: req.target_type,
            target_id: req.tool.to_string(),
            resource_scope,
            resource_id,
            args_fingerprint: fingerprint,
            session_id: Some(self.session_id.clone()),
            package_id: req.package_id.to_string(),
            instance_id: Some(req.instance_id),
            context_id: Some(req.context_id),
            call_id: req.call_id.to_string(),
            operation_id: operation_id_of(req.input_json),
        }
    }

    /// Bind an outcome to the run for the admitted grant. Client operation IDs
    /// may repeat, even within a single pane.
    fn admitted_run(&self, binding: &ExactBinding, grant_id: &str) -> Option<RunHandle> {
        let owner = binding.owner();
        let resolutions = self.resolutions.lock().unwrap_or_else(|e| e.into_inner());
        let runs = self.continuations.lock().unwrap_or_else(|e| e.into_inner());
        let mut candidates = runs.values().filter(|row| {
            row.actor == owner
                && row.request_fingerprint.is_none()
                && if binding.operation_id.is_empty() {
                    row.correlation_id.as_deref() == Some(&binding.call_id)
                } else {
                    row.operation_id.as_deref() == Some(&binding.operation_id)
                        || row.correlation_id.as_deref() == Some(&binding.operation_id)
                }
        });
        let mut decisions = candidates.clone().filter(|row| {
            row.needs_you_id
                .as_ref()
                .and_then(|id| resolutions.get(id))
                .is_some_and(|(_, granted)| !grant_id.is_empty() && granted == grant_id)
        });
        if let Some(exact) = decisions.next() {
            return decisions.next().is_none().then(|| exact.handle());
        }
        // A question may track an operation without issuing its grant. A
        // different approval's run cannot serve as that tracking record.
        let first = candidates.next()?;
        (first.resume_condition.as_deref() != Some("approval_click") && candidates.next().is_none())
            .then(|| first.handle())
    }

    pub(crate) fn admit_agent_run(
        &self,
        req: AdmitRequest<'_>,
        scope: &super::AgentRunScope,
    ) -> Admission {
        self.admit_inner(req, None, None, Some(scope))
    }

    fn admit_inner(
        &self,
        req: AdmitRequest<'_>,
        posture: Option<&crate::broker::PermissionPosture>,
        ask: Option<&super::ask::Ask>,
        agent_run: Option<&super::AgentRunScope>,
    ) -> Admission {
        let resource_class = snake(&req.target_type);
        let trace = |decision: &str, mechanism: &str, outcome_ref: &str| {
            super::principal::AdmissionTrace {
                principal: req.principal,
                effect: req.tool,
                resource_class: &resource_class,
                decision,
                mechanism,
                call_id: req.call_id,
                outcome_ref,
            }
            .emit();
        };
        let Ok(fingerprint) = fingerprint_args(req.input_json) else {
            trace("deny", "invalid_arguments", "code=invalid_argument");
            return Admission::Denied {
                code: "invalid_argument",
            };
        };
        if req.workspace_root.as_os_str().is_empty() {
            trace("deny", "missing_workspace", "code=permission_denied");
            return Admission::Denied {
                code: "permission_denied",
            };
        }
        let mut binding = self.exact_binding(&req, fingerprint);
        binding.agent_run = agent_run.cloned();
        let request = PermissionRequest::exact(&binding);
        // Secret workers may file simultaneously. Finish publishing and auditing
        // the card before another worker files one or a click resolves it.
        let _filing = binding
            .target_type
            .is_live_secret(req.tool, req.trust_origin)
            .then(|| self.decision_lock.lock().unwrap_or_else(|e| e.into_inner()));
        self.expire_soft_grants();
        let now = self.now_secs();
        let decision = self.store().evaluate_at(&request, posture, now);
        let mechanism = if posture.is_some() {
            "grant_store+posture"
        } else {
            "grant_store"
        };
        match decision {
            Decision::Deny => {
                trace("deny", mechanism, "code=permission_denied");
                self.note_denial(
                    &binding.owner(),
                    &binding.call_id,
                    binding.resource_id.as_deref().unwrap_or(""),
                    &binding.operation_id,
                    "deny",
                );
                Admission::Denied {
                    code: "permission_denied",
                }
            }
            Decision::Allow => {
                let grant_id = self
                    .store()
                    .records()
                    .iter()
                    .find(|record| record.matches(&request, now) && record.duration_admissible())
                    .map(|record| record.grant_id.clone())
                    .unwrap_or_default();
                trace("allow", mechanism, &format!("grant={grant_id}"));
                Admission::Proceed {
                    grant_id,
                    fingerprint: binding.args_fingerprint.clone(),
                    resource_id: binding.resource_id.clone(),
                }
            }
            Decision::Ask => {
                let ask = ask
                    .cloned()
                    .unwrap_or_else(|| super::ask::Ask::from_request(req.tool, req.input_json));
                // A decision takes this lock first, so nobody can decide the
                // request before its `ask` row is in the audit chain. Secret
                // tools already hold it from `_filing`.
                let _publishing = _filing.is_none().then(|| {
                    self.decision_lock.lock().unwrap_or_else(|e| e.into_inner())
                });
                let id = self.persist_pending(&binding, req.tool, ask);
                trace("ask", mechanism, &format!("pending={id}"));
                let _ = self.audit_with(
                    &AuditFact {
                        kind: "ask".to_string(),
                        actor: binding.owner(),
                        call_id: binding.call_id.clone(),
                        grant_id: String::new(),
                        resource_id: binding.resource_id.clone().unwrap_or_default(),
                        args_fingerprint: binding.args_fingerprint.clone(),
                        operation_id: operation_id_of(req.input_json),
                        decision: "ask".to_string(),
                        revision_before: String::new(),
                        revision_after: String::new(),
                    },
                    serde_json::json!({
                        "context_id": req.context_id,
                        "pending_request_id": id,
                        "tool": req.tool,
                    }),
                );
                Admission::Required {
                    pending_request_id: id,
                }
            }
        }
    }

    fn persist_pending(
        &self,
        binding: &ExactBinding,
        tool: &str,
        mut ask: super::ask::Ask,
    ) -> String {
        let id = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = pending
                .iter()
                .find(|row| same_pending(row, binding))
                .cloned()
            {
                log::info!(
                    "permission_monitor: reuse pending {} for actor={} tool={}",
                    existing.id,
                    binding.actor.id(),
                    tool
                );
                let id = existing.id.clone();
                drop(pending);
                self.upsert_approval_needs_you(&existing);
                id
            } else {
                let id = format!("req_{}", uuid::Uuid::new_v4());
                ask.lifetimes = offered(binding, tool);
                log::info!(
                    "permission_monitor: pending {id} actor={} actor_kind={:?} tool={} resource={:?} scopes=[{}] lifetimes={:?}",
                    binding.actor.id(),
                    binding.actor.kind(),
                    tool,
                    binding.resource_id,
                    ask.verb_counts(),
                    ask.lifetimes
                );
                let row = Pending {
                    id: id.clone(),
                    binding: binding.clone(),
                    tool: tool.to_string(),
                    ask,
                    created_at: self.now_secs(),
                };
                self.upsert_approval_needs_you(&row);
                pending.push(row);
                id
            }
        };
        self.persist_queue();
        id
    }

    /// Whether an ask for `binding` is waiting on the person.
    pub(super) fn is_waiting(&self, binding: &ExactBinding) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|row| same_pending(row, binding))
    }

    /// Observe a recorded decision without consuming or recreating its grant.
    pub(crate) fn approval_resolution(&self, pending_id: &str) -> Option<ApprovalChoice> {
        self.resolutions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(pending_id)
            .map(|(choice, _)| *choice)
    }

    /// True when a desktop click already allowed this pending id.
    #[cfg(test)]
    pub fn approval_granted(&self, pending_id: &str) -> bool {
        matches!(
            self.approval_resolution(pending_id),
            Some(
                ApprovalChoice::Once
                    | ApprovalChoice::Session
                    | ApprovalChoice::Always
                    | ApprovalChoice::AllowTool
            )
        )
    }

    /// A test standing in for the click that decides `pending_id`.
    #[cfg(test)]
    pub fn approve_pending(&self, pending_id: &str, choice: ApprovalChoice) -> Result<(), String> {
        let evidence = DecisionEvidence::for_test(pending_id, &format!("{choice:?}"));
        self.decide_pending(&evidence, pending_id, choice)
    }

    /// Apply the person's decision on pending approval `pending_id` (stint
    /// 1285): only with evidence the surface showing it issued, for this
    /// request and this choice.
    pub(crate) fn decide_pending(
        &self,
        evidence: &DecisionEvidence,
        pending_id: &str,
        choice: ApprovalChoice,
    ) -> Result<(), String> {
        let decision = evidence.admit(pending_id, &format!("{choice:?}"))?;
        let result = self.approve_pending_inner(pending_id, choice, Some(decision));
        self.drain_retirements();
        result
    }

    /// End a pending ask with a plain deny: a timeout, a cancelled caller, a
    /// revoke. It narrows and writes no grant, so it needs no evidence.
    pub(crate) fn cancel_pending(&self, pending_id: &str) -> Result<(), String> {
        let result = self.approve_pending_inner(pending_id, ApprovalChoice::Deny, None);
        self.drain_retirements();
        result
    }

    /// Cancel this invocation's card or retire its Once if a click won the race.
    fn withdraw_live_ask(&self, pending: &str) -> Result<(), String> {
        if let Err(error) = self.cancel_pending(pending) {
            let resolution = self
                .resolutions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(pending)
                .cloned();
            match resolution {
                Some((ApprovalChoice::Once, id)) => {
                    let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
                    {
                        let mut store = self.store();
                        let Some(row) = store.records_mut().iter_mut().find(|r| r.grant_id == id)
                        else {
                            return Ok(());
                        };
                        // Leave it spent even if saving the revocation fails.
                        row.consumed = true;
                        row.bound_operation_id = None;
                    }
                    self.revoke_locked(&id)?;
                }
                Some(_) => (),
                None => return Err(error),
            }
        }
        Ok(())
    }

    fn approve_pending_inner(
        &self,
        pending_id: &str,
        choice: ApprovalChoice,
        evidence: Option<CoveredDecision<'_>>,
    ) -> Result<(), String> {
        if evidence.is_none() && choice != ApprovalChoice::Deny {
            log::info!("permission_monitor: refused {choice:?} on {pending_id}: no evidence");
            return Err("only the person at the desktop can decide this".to_string());
        }
        // Serialize the check and grant mutation, including concurrent desktop decisions.
        let _decision = self.decision_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self
            .resolutions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(pending_id)
        {
            return Err(format!("pending {pending_id} already resolved"));
        }
        let pending = {
            let rows = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            rows.iter().find(|row| row.id == pending_id).cloned()
        };
        let Some(pending) = pending else {
            return Err(format!("unknown pending request {pending_id}"));
        };
        let owner = pending.binding.owner();
        self.store().ensure_owner_active(&owner)?;
        refusal(&pending.binding, &pending.tool, choice).inspect_err(|error| {
            log::info!("permission_monitor: refused {choice:?} on {pending_id}: {error}");
        })?;
        if matches!(choice, ApprovalChoice::Deny | ApprovalChoice::DenyAlways) {
            let grant_id = if choice == ApprovalChoice::DenyAlways {
                let evidence = evidence.ok_or("deny always needs the person's decision")?;
                self.record_tool_scoped(&pending.binding, Decision::Deny, None, evidence)?
            } else {
                String::new()
            };
            if let (super::secret_folder::USE_FOLDER_TOOL, Some(_), Some(id)) = (
                pending.tool.as_str(),
                evidence,
                pending.binding.resource_id.clone(),
            ) {
                self.refused_folders
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((pending.binding.workspace_root.clone(), id));
            }
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|row| row.id != pending_id);
            let decision = if choice == ApprovalChoice::DenyAlways {
                "deny_always"
            } else {
                "deny"
            };
            let close_decision = if choice == ApprovalChoice::DenyAlways {
                "deny_always"
            } else {
                "denied"
            };
            let _ = self.audit_with(
                &AuditFact {
                    kind: "deny".to_string(),
                    actor: pending.binding.owner(),
                    call_id: pending.binding.call_id.clone(),
                    grant_id: grant_id.clone(),
                    resource_id: pending.binding.resource_id.clone().unwrap_or_default(),
                    args_fingerprint: pending.binding.args_fingerprint.clone(),
                    operation_id: String::new(),
                    decision: decision.to_string(),
                    revision_before: String::new(),
                    revision_after: String::new(),
                },
                serde_json::json!({
                    "context_id": pending.binding.context_id,
                    "pending_request_id": pending_id,
                    "choice": decision,
                }),
            );
            log::info!("permission_monitor: denied pending {pending_id} decision={decision}");
            let _ = self.close_needs_you(
                pending_id,
                NeedsYouResolution::Denied,
                close_decision,
                &grant_id,
            );
            // Publish the verdict after settling the card on the desktop.
            self.resolutions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pending_id.to_string(), (choice, grant_id.clone()));
            if choice == ApprovalChoice::DenyAlways && is_plugin_capability(&pending.binding) {
                self.settle_covered_pendings(&grant_id, choice);
            }
            self.note_retire_due("ask denied");
            return Ok(());
        }
        let (duration, session_id, expires_at) = match choice {
            ApprovalChoice::Once => (GrantDuration::Once, None, None),
            ApprovalChoice::Session | ApprovalChoice::AllowTool => (
                GrantDuration::Session,
                Some(self.session_id().to_string()),
                None,
            ),
            // A plugin allow or folder trust stands until revoked or reset.
            // It is keyed to the plugin id or folder, not to content (stint
            // 1279 owns content binding).
            ApprovalChoice::Always if pending.binding.target_type == TargetType::Package => {
                (GrantDuration::PackageIdentity, None, None)
            }
            ApprovalChoice::Always if is_standing_place(&pending.binding) => {
                (GrantDuration::Path, None, None)
            }
            ApprovalChoice::Always => (
                GrantDuration::Always,
                None,
                Some(self.now_secs() + ALWAYS_TTL_SECS),
            ),
            ApprovalChoice::Deny | ApprovalChoice::DenyAlways => {
                unreachable!("deny returned above")
            }
        };
        let plugin_capability = is_plugin_capability(&pending.binding);
        let mut binding = pending.binding.clone();
        binding.session_id = session_id.clone();
        if (plugin_capability && choice == ApprovalChoice::Always)
            || binding.target_type == TargetType::Package
        {
            binding.instance_id = None;
            binding.context_id = None;
        }
        let grant_id = format!("grant_{}", uuid::Uuid::new_v4());
        let mut record = GrantRecord::from_binding(
            &binding,
            Decision::Allow,
            duration,
            match choice {
                ApprovalChoice::Always => GrantSource::User,
                _ => GrantSource::Session,
            },
            &grant_id,
        );
        record.session_id = session_id;
        record.expires_at = expires_at;
        if record.is_secret_once() {
            // The host mints the call ID for the read or mutation on this connection.
            record.bound_operation_id = Some(binding.call_id.clone());
        }
        // A remembered CLI operation grant ignores argument bytes but never the
        // operation binding: values stay constrained by the definition's types.
        // A plugin's "Grant once" covers the one request it was shown for.
        record.args_unbound = choice == ApprovalChoice::AllowTool
            || (binding.target_type == TargetType::Capability
                && !(choice == ApprovalChoice::Once
                    && (binding.target_id == "pane.send" || plugin_capability)))
            || (binding.target_type == TargetType::CliOperation
                && matches!(choice, ApprovalChoice::Session | ApprovalChoice::Always));
        let evidence = evidence.ok_or("an allow needs the person's decision")?;
        // A grant the store would refuse writes no audit row.
        self.store().check_record(&record).inspect_err(|error| {
            log::error!("permission_monitor: {error}");
        })?;
        let durable = record.is_durable();
        let actor = binding.owner();
        let trace_extra = serde_json::json!({
            "context_id": binding.context_id,
            "pending_request_id": pending_id,
            "choice": match choice {
                ApprovalChoice::Once => "allow_once",
                ApprovalChoice::Session => "allow_session",
                ApprovalChoice::Always => "allow_until",
                ApprovalChoice::AllowTool => "allow_tool_session",
                ApprovalChoice::Deny | ApprovalChoice::DenyAlways => "deny",
            },
        });
        // The audit row is written before the grant exists (stint 1850). A
        // host that dies between the two leaves a row and no grant, and the
        // ask is put again. Saved first, the grant came back at the next
        // start with no row.
        self.audit_with(
            &AuditFact {
                kind: "grant".to_string(),
                actor: actor.clone(),
                call_id: binding.call_id.clone(),
                grant_id: grant_id.clone(),
                resource_id: binding.resource_id.unwrap_or_default(),
                args_fingerprint: binding.args_fingerprint,
                operation_id: String::new(),
                decision: match choice {
                    ApprovalChoice::Once => "allow_once",
                    ApprovalChoice::Session => "allow_session",
                    ApprovalChoice::Always => "allow_until",
                    ApprovalChoice::AllowTool => "allow_tool_session",
                    ApprovalChoice::Deny | ApprovalChoice::DenyAlways => "deny",
                }
                .to_string(),
                revision_before: String::new(),
                revision_after: String::new(),
            },
            trace_extra,
        )
        .map_err(|error| {
            if durable {
                grant_not_saved(&error)
            } else {
                error
            }
        })?;
        #[cfg(test)]
        if self.die_mid_decision.load(Ordering::SeqCst) {
            return Err("injected: the host died between the decision's writes".to_string());
        }
        // Its own statement, so the store guard is gone before the arm below
        // audits: auditing takes `admission`, and an admission takes
        // `admission` and then the store.
        let saved = self
            .store()
            .save_decisions("approve_pending", vec![record], evidence);
        if let Err(error) = saved {
            if error.contains(super::seal::RESTART_TO_RECONCILE) {
                // The durable outcome is unknown here. Leave the original
                // click in the audit and the request pending in this session.
                log::info!("permission_monitor: {grant_id} awaits seal reconciliation ({error})");
                return Err(error);
            }
            log::error!("permission_monitor: {grant_id} was audited and then not stored: {error}");
            #[cfg(test)]
            {
                let hook = self
                    .unsaved_grant_hook
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            // The row above names a grant that does not stand. This one
            // carries the same call id, so a trace filtered by call keeps both.
            if let Err(unvoided) = self.audit_with(
                &AuditFact {
                    kind: "revoke".to_string(),
                    actor,
                    call_id: binding.call_id,
                    grant_id: grant_id.clone(),
                    resource_id: String::new(),
                    args_fingerprint: String::new(),
                    operation_id: String::new(),
                    decision: "not_saved".to_string(),
                    revision_before: String::new(),
                    revision_after: String::new(),
                },
                serde_json::json!({
                    "context_id": binding.context_id,
                    "pending_request_id": pending_id,
                }),
            ) {
                log::warn!(
                    "permission_monitor: the not_saved correction for {grant_id}, which is not stored, could not be confirmed: {unvoided}"
                );
            }
            return Err(error);
        }
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|row| row.id != pending_id);
        log::info!("permission_monitor: approved pending {pending_id} as {grant_id}");
        let _ = self.close_needs_you(
            pending_id,
            NeedsYouResolution::Approved,
            "approved",
            &grant_id,
        );
        // Publish the verdict after settling the card on the desktop.
        self.resolutions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pending_id.to_string(), (choice, grant_id.clone()));
        if plugin_capability && choice != ApprovalChoice::Once {
            self.settle_covered_pendings(&grant_id, choice);
        }
        self.note_retire_due("ask approved");
        Ok(())
    }

    /// After a standing plugin capability decision is stored, end every other
    /// waiting plugin capability ask it already answers, in any pane, so no
    /// stale prompt is left to click (stint 1489). Each settled ask records
    /// `choice` as its resolution, closes its Needs-you item with the covering
    /// grant, and is audited.
    fn settle_covered_pendings(&self, grant_id: &str, choice: ApprovalChoice) {
        let now = self.now_secs();
        let waiting: Vec<Pending> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|row| is_plugin_capability(&row.binding))
            .cloned()
            .collect();
        let covered: Vec<(Pending, Decision)> = {
            let store = self.store();
            waiting
                .into_iter()
                .filter_map(|row| {
                    let request = PermissionRequest::exact(&row.binding);
                    match store.evaluate_at(&request, None, now) {
                        Decision::Ask => None,
                        decided => Some((row, decided)),
                    }
                })
                .collect()
        };
        for (row, decision) in covered {
            let settled = if decision == Decision::Deny {
                ApprovalChoice::DenyAlways
            } else {
                choice
            };
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|pending| pending.id != row.id);
            self.resolutions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(row.id.clone(), (settled, grant_id.to_owned()));
            let (kind, label, resolution) = if decision == Decision::Deny {
                ("deny", "deny_always", NeedsYouResolution::Denied)
            } else {
                ("grant", "covered", NeedsYouResolution::Approved)
            };
            let _ = self.audit_with(
                &AuditFact {
                    kind: kind.to_string(),
                    actor: row.binding.owner(),
                    call_id: row.binding.call_id.clone(),
                    grant_id: grant_id.to_string(),
                    resource_id: row.binding.resource_id.clone().unwrap_or_default(),
                    args_fingerprint: row.binding.args_fingerprint.clone(),
                    operation_id: String::new(),
                    decision: label.to_string(),
                    revision_before: String::new(),
                    revision_after: String::new(),
                },
                serde_json::json!({
                    "context_id": row.binding.context_id,
                    "pending_request_id": row.id,
                    "choice": label,
                }),
            );
            let _ = self.close_needs_you(&row.id, resolution, label, grant_id);
            log::info!(
                "permission_monitor: settled pending {} by standing {} {grant_id}",
                row.id,
                decision.as_str()
            );
        }
        self.persist_queue();
    }

    /// File an agent question or a blocked run. Gate approvals are filed by admission.
    pub fn file_needs_you(&self, filed: NeedsYouFile) -> Result<String, String> {
        self.file_needs_you_with_details(filed, None)
    }

    /// File an agent question or blocked run with optional structured question
    /// metadata and durable continuation binding. Returns the item id.
    pub fn file_needs_you_with_details(
        &self,
        filed: NeedsYouFile,
        details: Option<NeedsYouDetails>,
    ) -> Result<String, String> {
        if filed.kind.is_approval() {
            return Err("approval items are filed by the permission gate".to_string());
        }
        if filed.actor.label().is_empty() || filed.summary.is_empty() {
            return Err("needs-you actor and summary are required".to_string());
        }
        let now = self.now_secs();
        let explicit = |details: &Option<NeedsYouDetails>| {
            details.as_ref().is_some_and(|details| details.explicit_ask)
        };
        let (id, record) = {
            let mut map = self.needs_you.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tag) = filed.run_tag.as_deref() {
                if let Some(existing) = map.values().find(|row| {
                    row.resolution.is_none()
                        && row.kind == filed.kind
                        && row.actor == filed.actor
                        && row.run_tag.as_deref() == Some(tag)
                        // A state report may end the open row, and with it the ask.
                        && (explicit(&row.details) || !explicit(&details))
                        && (!matches!(
                            filed.kind,
                            NeedsYouKind::Question | NeedsYouKind::BlockedRun
                        ) || (row.resource == filed.resource
                            && row.summary == filed.summary
                            && match (row.details.as_ref(), details.as_ref()) {
                                (Some(a), Some(b))
                                    if a.correlation_id.is_some() || b.correlation_id.is_some() =>
                                {
                                    a.correlation_id == b.correlation_id
                                }
                                _ => true,
                            }))
                        && (filed.kind != NeedsYouKind::PermissionRequest
                            || row.resource == filed.resource)
                }) {
                    log::info!(
                        "needs_you: reuse {} kind={}",
                        existing.id,
                        existing.kind.as_str()
                    );
                    let id = existing.id.clone();
                    return Ok(id);
                }
            }
            let id = format!("ny_{}", uuid::Uuid::new_v4());
            let record = NeedsYouRecord {
                id: id.clone(),
                kind: filed.kind,
                actor: filed.actor,
                resource: filed.resource,
                summary: filed.summary,
                created_at: now,
                expires_at: filed.expires_at,
                run_tag: filed.run_tag,
                resolution: None,
                details: details.clone(),
                answer: None,
                ask: None,
            };
            log::info!(
                "needs_you: filed {} kind={} actor={} resource={}",
                record.id,
                record.kind.as_str(),
                record.actor,
                record.resource
            );
            map.insert(id.clone(), record.clone());
            (id, record)
        };
        self.remember_origin(&id);
        if matches!(
            record.kind,
            NeedsYouKind::Question | NeedsYouKind::BlockedRun
        ) {
            let det = details.unwrap_or_default();
            self.insert_continuation(ContinuationRecord {
                run_id: format!("run_{}", uuid::Uuid::new_v4()),
                operation_id: record.run_tag.clone(),
                correlation_id: det.correlation_id,
                session_id: det.session_id,
                pane_id: det.pane_id,
                context_id: det.context_id,
                actor: record.actor.clone(),
                target_resource: record.resource.clone(),
                request_fingerprint: None,
                expected_revision: det.expected_revision,
                needs_you_id: Some(id.clone()),
                resume_condition: Some(record.kind.as_str().to_string()),
                state: ContinuationState::WaitingUser,
                resolution: None,
                answer: None,
                run_outcome: None,
                receipt: None,
                origin_session: self.session_id.clone(),
                created_at: now,
                updated_at: now,
            });
        }
        if record.kind != NeedsYouKind::Keychain {
            self.persist_queue();
        }
        Ok(id)
    }

    /// Answer an open creative `Question` or `BlockedRun` item.
    ///
    /// Never writes a `GrantRecord` or widens tool permissions. Refuses approval
    /// kinds (`ApprovalClick`, `PermissionChange`, `Integrity`, `Keychain`) on all
    /// surfaces, and refuses unauthenticated agent-pane callers so a model or tool
    /// call inside the pane cannot forge a human answer.
    fn answer_needs_you(
        &self,
        id: &str,
        answer: &str,
    ) -> Result<NeedsYouReceipt, NeedsYouResolveError> {
        let answer_trimmed = answer.trim();
        if answer_trimmed.is_empty() {
            return Err(NeedsYouResolveError::Failed(
                "needs-you answer cannot be empty".to_string(),
            ));
        }
        let row = self.needs_you_of(id);
        let kind = row.as_ref().map(|r| r.kind);
        let is_question_kind = matches!(
            kind,
            Some(NeedsYouKind::Question | NeedsYouKind::BlockedRun)
        );
        if !is_question_kind {
            log::info!(
                "needs_you: refused answer {id} kind={}",
                kind.map(NeedsYouKind::as_str).unwrap_or("unknown")
            );
            self.refuse_client_resolve(id);
            return Err(NeedsYouResolveError::Refused);
        }
        let Some(row) = row else {
            return Err(NeedsYouResolveError::Failed(format!(
                "unknown needs-you item {id}"
            )));
        };
        if let Some(details) = &row.details {
            if !details.choices.is_empty()
                && !details.allow_free_text
                && !details.choices.iter().any(|c| c == answer_trimmed)
            {
                return Err(NeedsYouResolveError::Failed(format!(
                    "answer is not one of the {} allowed choices",
                    details.choices.len()
                )));
            }
        }
        let _guard = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        self.expire_needs_you_locked();
        if let Some(current) = self.needs_you_of(id) {
            if let Some(resolution) = current.resolution {
                log::info!("needs_you: answer {id} already {}", resolution.as_str());
                return Ok(NeedsYouReceipt {
                    id: id.to_string(),
                    resolution,
                    already: true,
                    run_outcome: self.stored_outcome(id),
                });
            }
        }
        {
            let mut map = self.needs_you.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(item) = map.get_mut(id) {
                item.answer = Some(answer_trimmed.to_string());
            }
        }
        let outcome = self.run_outcome_for(id);
        if !self.close_needs_you(id, NeedsYouResolution::Approved, "answered", "") {
            if let Some(existing) = self.resolved_receipt(id, true) {
                return Ok(existing);
            }
            return Err(NeedsYouResolveError::Failed(format!(
                "needs-you item {id} could not be audited"
            )));
        }
        self.run_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), outcome);
        self.update_continuation_on_needs_you(
            id,
            NeedsYouResolution::Approved,
            Some(answer_trimmed.to_string()),
            outcome,
        );
        log::info!(
            "needs_you: desktop answered {id} run_outcome={}",
            outcome.as_str()
        );
        self.resolved_receipt(id, false).ok_or_else(|| {
            NeedsYouResolveError::Failed(format!("needs-you item {id} was not resolved"))
        })
    }

    /// Withdraw open agent-filed `Question` and `BlockedRun` attention items
    /// for this pane lifetime that `end` ends.
    ///
    /// Never records an approval or mints a grant, and never touches
    /// broker-filed items (`ApprovalClick`, `PermissionChange`,
    /// `PermissionRequest`, `Integrity`, `Keychain`).
    pub(crate) fn withdraw_agent_needs_you(
        &self,
        owner: &PanePrincipal,
        end: AgentQuestionEnd,
        held: &[String],
    ) -> Vec<String> {
        let _guard = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        let agent_exited = end == AgentQuestionEnd::AgentExited;
        let matching_ids: Vec<String> = self
            .needs_you
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|row| {
                row.resolution.is_none()
                    && matches!(row.kind, NeedsYouKind::Question | NeedsYouKind::BlockedRun)
                    && row.actor.pane() == Some(owner)
                    && (agent_exited || !row.is_claude_question())
                    && !held.contains(&row.id)
                    && end.ends(row)
            })
            .map(|row| row.id.clone())
            .collect();
        matching_ids
            .into_iter()
            .filter(|id| {
                let (decision, outcome) = if agent_exited {
                    (AGENT_EXIT_WITHDRAWAL, RunOutcome::Canceled)
                } else {
                    ("withdrawn", self.run_outcome_for(id))
                };
                self.withdraw_locked(id, decision, end.as_str(), outcome)
            })
            .collect()
    }

    /// Close the question behind a continuation its own agent canceled.
    pub(crate) fn withdraw_canceled_question(&self, run: &ContinuationRecord) {
        let Some(id) = run.needs_you_id.as_deref() else {
            return;
        };
        let _guard = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        if self.needs_you_of(id).is_some_and(|row| {
            row.actor == run.actor
                && matches!(row.kind, NeedsYouKind::Question | NeedsYouKind::BlockedRun)
        }) {
            self.withdraw_locked(id, "withdrawn", "canceled", self.run_outcome_for(id));
        }
    }

    fn withdraw_locked(
        &self,
        id: &str,
        decision: &str,
        reason: &str,
        outcome: RunOutcome,
    ) -> bool {
        if !self.close_needs_you(id, NeedsYouResolution::Denied, decision, "") {
            return false;
        }
        self.run_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), outcome);
        log::info!(
            "needs_you: withdrew {id} reason={reason} run_outcome={}",
            outcome.as_str()
        );
        true
    }

    pub(crate) fn finish_claude_question(
        &self,
        id: &str,
        reason: &str,
        effective_answer: Option<String>,
    ) -> Result<(), String> {
        let _resolve = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        let Some(row) = self
            .needs_you_of(id)
            .filter(NeedsYouRecord::is_claude_question)
        else {
            return Err(format!("unknown Claude question {id}"));
        };
        if row.resolution.is_none()
            && !self.close_needs_you_as(
                id,
                NeedsYouResolution::Retired,
                &format!("retired:{reason}"),
                "",
                Some("host"),
            )
        {
            // A dead waiter cannot be made usable by an audit retry.
            self.dismiss_without_audit(id, NeedsYouResolution::Retired);
        }

        let run = self
            .host_records()
            .run(id)
            .ok_or_else(|| format!("missing continuation for Claude question {id}"))?;
        let state = if effective_answer.is_some() {
            ContinuationState::Completed
        } else if run.answer.is_some() {
            ContinuationState::OutcomeUnknown
        } else {
            ContinuationState::Canceled
        };
        let receipt = effective_answer
            .as_ref()
            .map(|answer| format!(r#"{{"answers":{answer}}}"#));
        self.settle_continuation(&run.handle(), state, receipt, Some(effective_answer))?;
        Ok(())
    }

    /// Close the exact incarnation under the same locks as desktop decisions
    /// and permit commits. The live store also refuses a late producer.
    pub(crate) fn retire_pane(&self, owner: &PanePrincipal) {
        {
            let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
            self.store().retire_pane(owner);
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
        self.retire_requester_approvals(std::slice::from_ref(owner), &[], None);
        self.note_retire_due("pane closed");
        self.drain_retirements();
        log::info!("permission_monitor: retired grants for {}", owner.label());
    }

    /// Retire approvals owned by a removed pane or context without granting them.
    pub(crate) fn retire_requester_approvals(
        &self,
        owners: &[PanePrincipal],
        plugin_panes: &[u64],
        context_id: Option<u64>,
    ) {
        let _resolve = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        let _decision = self.decision_lock.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<String> = self
            .needs_you
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|row| {
                row.resolution.is_none()
                    && row.kind == NeedsYouKind::ApprovalClick
                    && (row.actor.pane().is_some_and(|owner| owners.contains(owner))
                        || (matches!(
                            row.actor,
                            RecordOwner::Actor {
                                actor_type: ActorType::Plugin,
                                ..
                            }
                        ) && row
                            .details
                            .as_ref()
                            .and_then(|d| d.pane_id)
                            .is_some_and(|id| plugin_panes.contains(&id)))
                        || context_id.is_some_and(|id| {
                            row.details.as_ref().and_then(|d| d.context_id) == Some(id)
                        }))
            })
            .map(|row| row.id.clone())
            .collect();
        self.retire_approvals_locked(ids, "requester_gone");
    }

    /// Retire these open approval asks without granting them: their requester
    /// is gone (a Python pane's runtime was replaced, stint 1489).
    fn retire_pending_asks(&self, records: &Records<'_>, ids: &[String]) {
        let _resolve = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        let _decision = self.decision_lock.lock().unwrap_or_else(|e| e.into_inner());
        let open: Vec<String> = self
            .needs_you
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|row| {
                row.resolution.is_none()
                    && row.kind == NeedsYouKind::ApprovalClick
                    && records.visible(&row.actor)
                    && ids.contains(&row.id)
            })
            .map(|row| row.id.clone())
            .collect();
        self.retire_approvals_locked(open, "requester_gone");
    }

    /// Close each ask as retired, cancel its continuation, drop its pending
    /// row and record a deny resolution. `reason` names why in the audit
    /// (`retired:<reason>`). Callers hold the resolve and decision locks.
    fn retire_approvals_locked(&self, ids: Vec<String>, reason: &str) {
        if ids.is_empty() {
            return;
        }
        let decision = format!("retired:{reason}");
        for id in ids {
            if !self.close_needs_you_as(
                &id,
                NeedsYouResolution::Retired,
                &decision,
                "",
                Some("host"),
            ) {
                log::error!(
                    "needs_you: cancellation audit failed for {id} reason={reason}; failing closed"
                );
                self.dismiss_without_audit(&id, NeedsYouResolution::Retired);
            }
            self.update_continuation_on_needs_you(
                &id,
                NeedsYouResolution::Retired,
                None,
                RunOutcome::AskGone,
            );
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|row| row.id != id);
            self.resolutions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone(), (ApprovalChoice::Deny, String::new()));
            self.run_outcomes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone(), RunOutcome::AskGone);
            log::info!("needs_you: cancelled {id} reason={reason}");
        }
        self.persist_queue();
    }

    /// Return one `NeedsYouRecord` (open or resolved) by id.
    fn get_needs_you(&self, id: &str) -> Option<NeedsYouRecord> {
        self.expire_needs_you();
        self.needs_you_of(id)
    }

    /// Return all `NeedsYouRecord`s (open and resolved) in creation order.
    fn all_needs_you(&self) -> Vec<NeedsYouRecord> {
        self.expire_needs_you();
        let mut rows: Vec<NeedsYouRecord> = self
            .needs_you
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        rows
    }

    /// Drop expired open items, denying each one once.
    pub fn expire_needs_you(&self) {
        self.expire_soft_grants();
        let guard = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        self.sweep_locked(&guard);
    }

    fn sweep_locked(&self, guard: &std::sync::MutexGuard<'_, ()>) {
        self.expire_needs_you_locked();
        // Time removes entries without a mutation (a grant or soft grant
        // expiring, a session ending), so the sweep also retires (stint 1383).
        self.retire_due.store(false, Ordering::SeqCst);
        self.retire_stale_locked(guard, "expiry");
    }

    fn expire_needs_you_locked(&self) {
        let now = self.now_secs();
        let due: Vec<NeedsYouRecord> = self
            .needs_you
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|row| {
                row.resolution.is_none() && row.expires_at.is_some_and(|expires| now >= expires)
            })
            .cloned()
            .collect();
        for row in due {
            if !self.close_needs_you(&row.id, NeedsYouResolution::Denied, "auto_denied", "") {
                continue;
            }
            self.update_continuation_on_needs_you(
                &row.id,
                NeedsYouResolution::Denied,
                None,
                RunOutcome::OutcomeUnknown,
            );
            log::info!(
                "needs_you: auto-denied {} kind={}",
                row.id,
                row.kind.as_str()
            );
            if row.kind.is_approval() {
                if let Err(error) = self.cancel_pending(&row.id) {
                    log::info!("needs_you: auto-deny pending {} failed: {error}", row.id);
                }
            }
        }
    }

    /// Open items, after expired ones have been auto-denied.
    fn list_needs_you(&self) -> Vec<NeedsYouRecord> {
        // Expiry only: a list does not retire (stint 1383); the frame loop's
        // `expire_needs_you` sweep and the mutation sites do.
        self.expire_soft_grants();
        let guard = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        self.expire_needs_you_locked();
        drop(guard);
        let rows = self.open_needs_you();
        log::info!("needs_you: list open count={}", rows.len());
        rows
    }

    /// Open items without expiring. The frame loop expires; the badge only reads.
    fn open_needs_you(&self) -> Vec<NeedsYouRecord> {
        let mut rows: Vec<NeedsYouRecord> = self
            .needs_you
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|row| row.resolution.is_none())
            .cloned()
            .collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        rows
    }

    /// Resolve one item from `surface`. The single entry point for every
    /// surface: the desktop click and the command socket both
    /// come through here, and `NeedsYouKind::surface_may_resolve` decides. A
    /// refused decision leaves the item open and audits `refused_resolve`. For
    /// an unknown id a non-desktop approve is still refused; a deny reports
    /// the unknown id.
    /// Approve Needs-you item `id` with the evidence the surface showing it
    /// issued (stint 1285).
    pub(crate) fn resolve_needs_you_decided(
        &self,
        evidence: DecisionEvidence,
        id: &str,
    ) -> Result<NeedsYouReceipt, NeedsYouResolveError> {
        let decision = evidence
            .admit(id, "approve")
            .map_err(|_| NeedsYouResolveError::Refused)?;
        self.resolve_needs_you_on(id, true, ResolveSurface::Desktop, Some(decision))
    }

    /// Refuse or dismiss Needs-you item `id` at the desktop. It narrows.
    pub(crate) fn dismiss_needs_you_at_desktop(
        &self,
        id: &str,
    ) -> Result<NeedsYouReceipt, NeedsYouResolveError> {
        if self.needs_you_of(id).is_some_and(|row| row.is_typed_question()) {
            return self.dismiss_typed_question(id);
        }
        self.resolve_needs_you_on(id, false, ResolveSurface::Desktop, None)
    }

    fn dismiss_typed_question(&self, id: &str) -> Result<NeedsYouReceipt, NeedsYouResolveError> {
        let _guard = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        self.expire_needs_you_locked();
        let already = !self.withdraw_locked(id, "dismissed", "dismissed", RunOutcome::Dismissed);
        self.resolved_receipt(id, already).ok_or_else(|| {
            NeedsYouResolveError::Failed(format!("needs-you item {id} could not be audited"))
        })
    }

    /// Close an agent-finished notice once its result was opened. It grants
    /// nothing, so it takes no evidence; any other kind is refused.
    pub(crate) fn close_agent_done_item(&self, id: &str) -> Result<NeedsYouReceipt, String> {
        if self.needs_you_of(id).map(|row| row.kind) != Some(NeedsYouKind::AgentDone) {
            return Err(format!("{id} is not an agent result notice"));
        }
        let result = self.resolve_needs_you_locked(id, true, None);
        self.drain_retirements();
        result
    }

    /// A test standing in for a desktop decision on this item.
    #[cfg(test)]
    fn resolve_needs_you_for_test(
        &self,
        id: &str,
        approve: bool,
    ) -> Result<NeedsYouReceipt, String> {
        let evidence = DecisionEvidence::for_test(id, "approve");
        let decision = evidence.admit(id, "approve").ok().filter(|_| approve);
        self.resolve_needs_you(id, approve, decision)
    }

    #[cfg(test)]
    pub(super) fn apply_mutation_for_test(&self, id: &str, action: &str) -> PermissionMutation {
        self.apply_choice_for_test(id, action, ApprovalChoice::Always)
    }

    #[cfg(test)]
    pub(super) fn apply_choice_for_test(
        &self,
        id: &str,
        action: &str,
        choice: ApprovalChoice,
    ) -> PermissionMutation {
        let evidence = DecisionEvidence::for_test(id, action);
        // As `mutate_entry`: the sweep cannot see the swap, and what it
        // removed retires from settled state.
        let outcome = {
            let _mutating = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
            self.apply_mutation(id, action, evidence.admit(id, action).ok(), choice)
        };
        self.drain_retirements();
        outcome
    }

    /// A resolve from the command socket: it can never approve.
    /// Answer Needs-you question `id` with the person's answer (stint 1285).
    pub(crate) fn answer_needs_you_decided(
        &self,
        evidence: DecisionEvidence,
        id: &str,
        answer: &str,
    ) -> Result<NeedsYouReceipt, NeedsYouResolveError> {
        if !evidence.covers(id, answer) {
            log::info!("needs_you: refused desktop answer {id}: evidence is for another request or answer");
            return Err(NeedsYouResolveError::Refused);
        }
        self.answer_needs_you(id, answer)
    }

    /// A test standing in for the surface: a desktop approval carries the
    /// evidence a click would.
    #[cfg(test)]
    pub fn resolve_needs_you_from(
        &self,
        id: &str,
        approve: bool,
        surface: ResolveSurface,
    ) -> Result<NeedsYouReceipt, NeedsYouResolveError> {
        let evidence = (approve && surface == ResolveSurface::Desktop)
            .then(|| DecisionEvidence::for_test(id, "approve"));
        let decision = evidence.as_ref().and_then(|e| e.admit(id, "approve").ok());
        self.resolve_needs_you_on(id, approve, surface, decision)
    }

    fn resolve_needs_you_on(
        &self,
        id: &str,
        approve: bool,
        surface: ResolveSurface,
        evidence: Option<CoveredDecision<'_>>,
    ) -> Result<NeedsYouReceipt, NeedsYouResolveError> {
        let kind = self.needs_you_of(id).map(|row| row.kind);
        let allowed = match kind {
            Some(kind) => kind.surface_may_resolve(surface, approve),
            None => surface == ResolveSurface::Desktop || !approve,
        };
        if !allowed {
            log::info!(
                "needs_you: refused {} resolve {id} kind={} approve={approve}",
                surface.as_str(),
                kind.map(NeedsYouKind::as_str).unwrap_or("unknown")
            );
            self.refuse_client_resolve(id);
            return Err(NeedsYouResolveError::Refused);
        }
        log::info!(
            "needs_you: {} resolve {id} approve={approve}",
            surface.as_str()
        );
        self.resolve_needs_you(id, approve, evidence)
            .map_err(NeedsYouResolveError::Failed)
    }

    /// Settle one item. A second call returns the first receipt. Private:
    /// every caller goes through `resolve_needs_you_on`. An approval carries
    /// the person's evidence; a refusal needs none.
    fn resolve_needs_you(
        &self,
        id: &str,
        approve: bool,
        evidence: Option<CoveredDecision<'_>>,
    ) -> Result<NeedsYouReceipt, String> {
        if approve && evidence.is_none() {
            log::info!("needs_you: refused approval of {id}: no evidence");
            return Err("only the person at the desktop can approve this".to_string());
        }
        let result = self.resolve_needs_you_locked(id, approve, evidence);
        // Retirements noted while the lock was held run now (stint 1383).
        self.drain_retirements();
        result
    }

    fn resolve_needs_you_locked(
        &self,
        id: &str,
        approve: bool,
        evidence: Option<CoveredDecision<'_>>,
    ) -> Result<NeedsYouReceipt, String> {
        let _guard = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        self.expire_needs_you_locked();
        let Some(row) = self.needs_you_of(id) else {
            return Err(format!("unknown needs-you item {id}"));
        };
        if let Some(resolution) = row.resolution {
            log::info!("needs_you: resolve {id} already {}", resolution.as_str());
            return Ok(NeedsYouReceipt {
                id: id.to_string(),
                resolution,
                already: true,
                run_outcome: self.stored_outcome(id),
            });
        }
        let final_resolution = if approve {
            NeedsYouResolution::Approved
        } else if row.kind == NeedsYouKind::Integrity {
            NeedsYouResolution::Acknowledged
        } else {
            NeedsYouResolution::Denied
        };
        let mut outcome = self.decision_run_outcome(id, final_resolution);
        match row.kind {
            NeedsYouKind::ApprovalClick => {
                let choice = if approve {
                    ApprovalChoice::Once
                } else {
                    ApprovalChoice::Deny
                };
                let applied = self.approve_pending_inner(id, choice, evidence);
                self.drain_retirements();
                if let Err(error) = applied {
                    if let Some(existing) = self.resolved_receipt(id, true) {
                        return Ok(existing);
                    }
                    return Err(error);
                }
            }
            NeedsYouKind::PermissionChange => {
                let widen = self
                    .widens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(id);
                // A record with no filed duration applies the narrowest one.
                let (entry_id, action, widen_duration) = match &widen {
                    Some(pending) => (
                        pending.entry_id.clone(),
                        pending.action.clone(),
                        pending.duration,
                    ),
                    None => {
                        let (entry_id, action) = split_widen_tag(row.run_tag.as_deref());
                        (entry_id, action, ApprovalChoice::Once)
                    }
                };
                let gone = entry_id.is_empty()
                    || action.is_empty()
                    || self.entry_by_id(&entry_id).is_none();
                if !approve {
                    if !self.close_needs_you(id, final_resolution, "denied", "") {
                        if let Some(existing) = self.resolved_receipt(id, true) {
                            return Ok(existing);
                        }
                        return Err(format!("needs-you item {id} could not be audited"));
                    }
                } else if gone {
                    // An approval for an ask or entry that is gone changes
                    // nothing and is recorded as retired, not approved.
                    if !self.retire_item(id, &entry_id, "approved after the ask was gone") {
                        return Err(format!("needs-you item {id} could not be audited"));
                    }
                    outcome = RunOutcome::AskGone;
                } else {
                    // Apply first: the item is recorded approved only once the
                    // change is real. This item is not open to retirement
                    // meanwhile, because retirement waits for `needs_resolve`.
                    match self.apply_mutation(&entry_id, &action, evidence, widen_duration) {
                        PermissionMutation::Applied { .. } => {
                            log::info!(
                                "needs_you: permission change {id} applied action={action} entry={entry_id}"
                            );
                            if !self.close_needs_you(id, final_resolution, "approved", "") {
                                if let Some(existing) = self.resolved_receipt(id, true) {
                                    return Ok(existing);
                                }
                                return Err(format!("needs-you item {id} could not be audited"));
                            }
                        }
                        PermissionMutation::Missing { .. } => {
                            if !self.retire_item(id, &entry_id, "entry gone during approval") {
                                return Err(format!("needs-you item {id} could not be audited"));
                            }
                            outcome = RunOutcome::AskGone;
                        }
                        other => {
                            if let Some(widen) = widen {
                                self.widens
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(id.to_string(), widen);
                            }
                            let error = match other {
                                PermissionMutation::Rejected { error, .. } => error,
                                other => format!("unexpected outcome {}", mutation_label(&other)),
                            };
                            log::info!(
                                "needs_you: permission change {id} not applied ({error}); left open"
                            );
                            return Err(format!("permission change {id} was not applied: {error}"));
                        }
                    }
                }
            }
            NeedsYouKind::PermissionRequest => {
                let resolution = final_resolution;
                let mut decision = if approve { "approved" } else { "denied" };
                let mut minted_grant_id = String::new();
                if approve {
                    let det = row.details.clone().unwrap_or_default();
                    let tool = det
                        .tool
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(row.resource.as_str())
                        .to_string();
                    let target_run = det
                        .run_id
                        .clone()
                        .or_else(|| det.parent_run.clone())
                        .or_else(|| row.run_tag.clone())
                        .unwrap_or_default();
                    let ws_path = det
                        .workspace
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from);
                    if let Some(ws) = ws_path.as_deref() {
                        if !target_run.is_empty() {
                            // A sealed row bound to this run; the workspace's
                            // run file is never a grant source (stint 1285).
                            minted_grant_id = self.record_run_only_grant(
                                ws,
                                det.grant_actor.as_deref().unwrap_or(row.actor.stored_id()),
                                &target_run,
                                &tool,
                                row.actor.pane(),
                            )?;
                        } else if let Some(pane_id) = row.actor.pane() {
                            minted_grant_id = self.record_pane_session_grant(ws, pane_id, &tool)?;
                        }
                    } else if target_run.is_empty() {
                        if let Some(pane_id) = row.actor.pane() {
                            let fallback_ws = self
                                .profile_dir
                                .clone()
                                .unwrap_or_else(crate::config::config_dir);
                            minted_grant_id =
                                self.record_pane_session_grant(&fallback_ws, pane_id, &tool)?;
                        }
                    }
                    if minted_grant_id.is_empty() {
                        outcome = RunOutcome::OutcomeUnknown;
                        decision = "outcome_unknown";
                        log::warn!(
                            "needs_you: permission_request {id} approved without target run or pane; request could not be applied"
                        );
                    }
                }
                if !self.close_needs_you(id, resolution, decision, &minted_grant_id) {
                    if let Some(existing) = self.resolved_receipt(id, true) {
                        return Ok(existing);
                    }
                    return Err(format!("needs-you item {id} could not be audited"));
                }
            }
            NeedsYouKind::PolicyChange => {
                if approve {
                    let ask = row
                        .run_tag
                        .as_deref()
                        .and_then(super::host_policy::PolicyAsk::parse_tag)
                        .ok_or_else(|| format!("policy change {id} names nothing to turn on"))?;
                    let dir = self
                        .profile_dir
                        .clone()
                        .ok_or("no permission profile for a policy change")?;
                    let host = self.custody()?;
                    // Apply first: the item is recorded approved only once sealed.
                    super::host_policy::apply(&host, &dir, |sealed| ask.apply_to(sealed))
                        .map_err(|error| format!("policy change {id} was not sealed: {error}"))?;
                    log::info!("needs_you: policy change {id} sealed");
                }
                let decision = if approve { "approved" } else { "denied" };
                if !self.close_needs_you(id, final_resolution, decision, "") {
                    if let Some(existing) = self.resolved_receipt(id, true) {
                        return Ok(existing);
                    }
                    return Err(format!("needs-you item {id} could not be audited"));
                }
            }
            NeedsYouKind::Question
            | NeedsYouKind::BlockedRun
            | NeedsYouKind::Integrity
            | NeedsYouKind::AgentDone => {
                let resolution = final_resolution;
                let decision = resolution.as_str();
                if !self.close_needs_you(id, resolution, decision, "") {
                    if let Some(existing) = self.resolved_receipt(id, true) {
                        return Ok(existing);
                    }
                    return Err(format!("needs-you item {id} could not be audited"));
                }
            }
            NeedsYouKind::Keychain => {
                if approve {
                    if let Err(error) = self.reload_after_keychain_prompt() {
                        log::error!(
                            "permission_seal: keychain prompt did not unlock the mac key: {error}"
                        );
                        return Err(error);
                    }
                }
                let resolution = final_resolution;
                let decision = if approve { "approved" } else { "denied" };
                let profile_dir = self
                    .profile_dir
                    .clone()
                    .or_else(|| {
                        self.audit_path
                            .as_ref()
                            .and_then(|path| path.parent())
                            .map(|path| path.to_path_buf())
                    })
                    .unwrap_or_else(crate::config::config_dir);
                let key_still_unreadable = !approve
                    && self
                        .custody()
                        .and_then(|host| super::seal::existing_mac_key(&host, &profile_dir))
                        .err()
                        .is_some_and(|error| super::host_key::is_key_unreadable(&error));
                if key_still_unreadable {
                    self.dismiss_without_audit(id, resolution);
                } else if !self.close_needs_you(id, resolution, decision, "") {
                    if let Some(existing) = self.resolved_receipt(id, true) {
                        return Ok(existing);
                    }
                    return Err(format!("needs-you item {id} could not be audited"));
                }
            }
        }
        self.run_outcomes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.to_string(), outcome);
        let settled = self
            .needs_you_of(id)
            .and_then(|row| row.resolution)
            .unwrap_or(final_resolution);
        self.update_continuation_on_needs_you(id, settled, None, outcome);
        log::info!("needs_you: resolve {id} run_outcome={}", outcome.as_str());
        self.resolved_receipt(id, false)
            .ok_or_else(|| format!("needs-you item {id} was not resolved"))
    }

    fn resolved_receipt(&self, id: &str, already: bool) -> Option<NeedsYouReceipt> {
        self.needs_you_of(id)
            .and_then(|row| row.resolution)
            .map(|resolution| NeedsYouReceipt {
                id: id.to_string(),
                resolution,
                already,
                run_outcome: self.stored_outcome(id),
            })
    }

    fn stored_outcome(&self, id: &str) -> RunOutcome {
        self.run_outcomes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(id)
            .copied()
            .unwrap_or(RunOutcome::OutcomeUnknown)
    }

    fn continuation_for_question(&self, question: &str) -> Option<ContinuationRecord> {
        self.continuations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .find(|run| run.needs_you_id.as_deref() == Some(question))
            .cloned()
    }

    fn run_outcome_for(&self, id: &str) -> RunOutcome {
        if self
            .continuation_for_question(id)
            .is_some_and(|record| record.run_outcome.as_deref() == Some("retry_required"))
        {
            RunOutcome::RetryRequired
        } else if self.origin_is_current(id) {
            RunOutcome::Unblocked
        } else {
            RunOutcome::OutcomeUnknown
        }
    }

    fn decision_run_outcome(&self, id: &str, resolution: NeedsYouResolution) -> RunOutcome {
        if resolution == NeedsYouResolution::Denied
            && self
                .continuation_for_question(id)
                .is_some_and(|record| record.request_fingerprint.is_some())
        {
            RunOutcome::Canceled
        } else {
            self.run_outcome_for(id)
        }
    }

    fn origin_is_current(&self, id: &str) -> bool {
        self.origins
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(id)
            .is_some_and(|origin| origin == &self.session_id)
    }

    fn remember_origin(&self, id: &str) {
        self.origins
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(id.to_string())
            .or_insert_with(|| self.session_id.clone());
    }

    fn needs_you_of(&self, id: &str) -> Option<NeedsYouRecord> {
        self.needs_you
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    fn upsert_approval_needs_you(&self, pending: &Pending) {
        let now = self.now_secs();
        let resource = pending
            .binding
            .resource_id
            .clone()
            .unwrap_or_else(|| pending.tool.clone());
        let mut map = self.needs_you.lock().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&pending.id) {
            drop(map);
            self.remember_origin(&pending.id);
            return;
        }
        let owner = pending.binding.owner();
        let details = NeedsYouDetails {
            choices: Vec::new(),
            allow_free_text: false,
            preview_refs: Vec::new(),
            correlation_id: (!pending.binding.operation_id.is_empty())
                .then(|| pending.binding.operation_id.clone())
                .or_else(|| Some(pending.binding.call_id.clone())),
            session_id: pending.binding.session_id.clone(),
            context_id: pending.binding.context_id,
            // A plugin's ask belongs to the pane that made it, so closing the
            // pane retires it (stint 1489).
            pane_id: if pending.binding.actor.kind() == ActorType::Plugin
                && matches!(
                    pending.binding.target_type,
                    TargetType::Capability | TargetType::CliOperation
                ) {
                pending.binding.instance_id
            } else {
                owner.pane().map(|pane| pane.number())
            },
            expected_revision: None,
            ..Default::default()
        };
        let record = NeedsYouRecord {
            id: pending.id.clone(),
            kind: NeedsYouKind::ApprovalClick,
            actor: owner.clone(),
            resource: resource.clone(),
            summary: if pending.binding.target_type == TargetType::Secret
                && (pending.binding.actor.kind() == ActorType::External
                    || pending.tool == "secret.exec")
                && super::command_secret_tool(&pending.tool)
            {
                pending.ask.summary()
            } else {
                format!("Allow {}", pending.tool)
            },
            created_at: now,
            expires_at: None,
            run_tag: Some(pending.binding.call_id.clone()),
            resolution: None,
            details: Some(details.clone()),
            answer: None,
            ask: Some(pending.ask.clone()),
        };
        log::info!(
            "needs_you: filed {} kind={} actor={} resource={}",
            record.id,
            record.kind.as_str(),
            record.actor,
            record.resource
        );
        map.insert(record.id.clone(), record);
        drop(map);
        self.remember_origin(&pending.id);
        let run_id = if !pending.binding.operation_id.is_empty() {
            pending.binding.operation_id.clone()
        } else {
            pending.binding.call_id.clone()
        };
        if !run_id.is_empty() {
            self.insert_continuation(ContinuationRecord {
                run_id: format!("run_{}", uuid::Uuid::new_v4()),
                operation_id: (!pending.binding.operation_id.is_empty())
                    .then(|| pending.binding.operation_id.clone()),
                correlation_id: details.correlation_id,
                session_id: details.session_id,
                pane_id: details.pane_id,
                context_id: details.context_id,
                actor: owner.clone(),
                target_resource: resource,
                request_fingerprint: (pending.tool == "pane.send")
                    .then(|| pending.binding.args_fingerprint.clone()),
                expected_revision: None,
                needs_you_id: Some(pending.id.clone()),
                resume_condition: Some("approval_click".to_string()),
                state: ContinuationState::WaitingUser,
                resolution: None,
                answer: None,
                run_outcome: None,
                receipt: None,
                origin_session: self.session_id.clone(),
                created_at: now,
                updated_at: now,
            });
        }
    }

    /// Retire stale items after a load, once every store they are checked
    /// against has loaded and verified. Clears the failed-audit memory.
    fn retire_after_load(&self, trigger: &str) {
        let guard = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
        self.retire_failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.retire_stale_locked(&guard, trigger);
    }

    /// After the Keychain reload replaced the grant store. Runs under the
    /// Keychain item's resolution, which holds `needs_resolve`, so it only
    /// marks retirement due; taking the lock here deadlocks.
    fn retire_after_reload(&self, trusted: bool) {
        self.retire_trusted.store(trusted, Ordering::SeqCst);
        if !trusted {
            return;
        }
        self.retire_failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.note_retire_due("keychain reload");
    }

    /// Note that an ask or entry was removed. The retirement itself runs in
    /// `drain_retirements`, under `needs_resolve`, once the mutation settled.
    fn note_retire_due(&self, trigger: &'static str) {
        *self
            .retire_trigger
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = trigger;
        self.retire_due.store(true, Ordering::SeqCst);
    }

    /// Run due retirements if `needs_resolve` is free. A holder of the lock
    /// (a resolve in progress) drains after it releases, so nothing is lost.
    fn drain_retirements(&self) {
        while self.retire_due.load(Ordering::SeqCst) {
            let guard = match self.needs_resolve.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return,
            };
            while self.retire_due.swap(false, Ordering::SeqCst) {
                let trigger = *self
                    .retire_trigger
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                self.retire_stale_locked(&guard, trigger);
            }
            drop(guard);
        }
    }

    /// Retire every open `PermissionChange` item whose ask or entry no longer
    /// exists (stint 1383): resolution `Retired`, audited as the host with the
    /// trigger, outcome `ask_gone`. Caller holds `needs_resolve`, so it never
    /// races a resolution and only sees settled state.
    fn retire_stale_locked(&self, _held: &std::sync::MutexGuard<'_, ()>, trigger: &str) {
        if !self.retire_trusted.load(Ordering::SeqCst) {
            return;
        }
        let candidates: Vec<(String, Option<String>)> = self
            .needs_you
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|row| row.kind == NeedsYouKind::PermissionChange && row.resolution.is_none())
            .map(|row| (row.id.clone(), row.run_tag.clone()))
            .collect();
        for (id, run_tag) in candidates {
            if self
                .retire_failed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&id)
            {
                continue;
            }
            let entry_id = self
                .widens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
                .map(|widen| widen.entry_id.clone())
                .unwrap_or_else(|| split_widen_tag(run_tag.as_deref()).0);
            if !entry_id.is_empty() && self.entry_by_id(&entry_id).is_some() {
                continue;
            }
            self.retire_item(&id, &entry_id, trigger);
        }
    }

    /// Close one permission-change item as retired by the host.
    fn retire_item(&self, id: &str, entry_id: &str, trigger: &str) -> bool {
        let decision = format!("retired:{trigger}");
        if !self.close_needs_you_as(id, NeedsYouResolution::Retired, &decision, "", Some("host")) {
            self.retire_failed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.to_string());
            log::error!(
                "needs_you: could not retire permission change {id} ({trigger}); not retried until the next load"
            );
            return false;
        }
        self.widens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        self.run_outcomes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.to_string(), RunOutcome::AskGone);
        self.update_continuation_on_needs_you(
            id,
            NeedsYouResolution::Retired,
            None,
            RunOutcome::AskGone,
        );
        log::info!(
            "needs_you: retired permission change {id}: entry {entry_id:?} no longer exists ({trigger})"
        );
        true
    }

    /// Mark an open item resolved and audit it. Returns false when it was already resolved
    /// or the audit write failed (the item stays open in that case).
    fn close_needs_you(
        &self,
        id: &str,
        resolution: NeedsYouResolution,
        decision: &str,
        grant_id: &str,
    ) -> bool {
        self.close_needs_you_as(id, resolution, decision, grant_id, None)
    }

    /// `close_needs_you` with the audit actor overridden (the host, when no
    /// person or requester decided it).
    fn close_needs_you_as(
        &self,
        id: &str,
        resolution: NeedsYouResolution,
        decision: &str,
        grant_id: &str,
        actor_override: Option<&str>,
    ) -> bool {
        let snapshot = {
            let mut map = self.needs_you.lock().unwrap_or_else(|e| e.into_inner());
            let Some(row) = map.get_mut(id) else {
                return false;
            };
            if row.resolution.is_some() {
                return false;
            }
            row.resolution = Some(resolution);
            row.clone()
        };
        let current_origin = self.origin_is_current(id);
        let audited_decision = if current_origin {
            decision.to_string()
        } else {
            match decision {
                "approved" | "denied" | "answered" => "outcome_unknown".to_string(),
                other => other.to_string(),
            }
        };
        let fact = AuditFact {
            kind: "needs_you".to_string(),
            actor: actor_override.map_or_else(
                || snapshot.actor.clone(),
                |label| RecordOwner::Host(label.into()),
            ),
            call_id: snapshot
                .run_tag
                .clone()
                .unwrap_or_else(|| snapshot.id.clone()),
            grant_id: grant_id.to_string(),
            resource_id: snapshot.resource.clone(),
            args_fingerprint: String::new(),
            operation_id: snapshot.id.clone(),
            decision: audited_decision,
            revision_before: String::new(),
            revision_after: snapshot.answer.clone().unwrap_or_default(),
        };
        if let Err(error) = self.audit(&fact) {
            log::error!("needs_you: audit failed for {id}: {error}");
            if let Some(row) = self
                .needs_you
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(id)
            {
                row.resolution = None;
            }
            return false;
        }
        let outcome = match decision {
            "outcome_unknown" => RunOutcome::OutcomeUnknown,
            "dismissed" => RunOutcome::Dismissed,
            AGENT_EXIT_WITHDRAWAL => RunOutcome::Canceled,
            _ => self.decision_run_outcome(id, resolution),
        };
        self.update_continuation_on_needs_you(id, resolution, snapshot.answer.clone(), outcome);
        log::info!("needs_you: resolved {id} {decision}");
        self.persist_queue();
        true
    }

    fn insert_continuation(&self, record: ContinuationRecord) {
        log::info!(
            "continuation: created {} for {}",
            record.run_id,
            record.actor
        );
        self.continuations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(record.run_id.clone(), record);
        self.persist_continuations();
    }

    /// Journal a pane send before its first side effect. The unknown marker
    /// prevents a crash or a lost reply from turning a retry into a replay.
    pub(crate) fn claim_pane_send(
        &self,
        operation_id: &str,
        actor: &PanePrincipal,
        context_id: u64,
        fingerprint: &str,
    ) -> Result<PaneSendClaim, String> {
        let mut map = self.continuations.lock().unwrap_or_else(|e| e.into_inner());
        let key = map
            .iter()
            .find(|(_, record)| {
                record.actor.pane() == Some(actor)
                    && record.operation_id.as_deref() == Some(operation_id)
            })
            .map(|(key, _)| key.clone());
        let now = self.now_secs();
        let previous = key.as_ref().and_then(|key| map.get(key).cloned());
        if let Some(record) = previous.as_ref() {
            if record.context_id != Some(context_id)
                || record.request_fingerprint.as_deref() != Some(fingerprint)
            {
                return Ok(PaneSendClaim::Conflict);
            }
            match record.state {
                ContinuationState::Completed => return Ok(PaneSendClaim::Completed),
                ContinuationState::Failed | ContinuationState::Canceled => {
                    return Ok(PaneSendClaim::Failed)
                }
                ContinuationState::OutcomeUnknown => return Ok(PaneSendClaim::OutcomeUnknown),
                ContinuationState::WaitingUser if record.resolution.is_none() => {
                    return Ok(PaneSendClaim::Waiting)
                }
                _ => {}
            }
        }
        let key = key.unwrap_or_else(|| format!("run_{}", uuid::Uuid::new_v4()));
        let mut record = previous.clone().unwrap_or(ContinuationRecord {
            run_id: key.clone(),
            operation_id: Some(operation_id.to_string()),
            correlation_id: Some(operation_id.to_string()),
            session_id: Some(self.session_id.clone()),
            pane_id: Some(actor.number()),
            context_id: Some(context_id),
            actor: RecordOwner::Pane(actor.clone()),
            target_resource: "pane.send".to_string(),
            request_fingerprint: Some(fingerprint.to_string()),
            expected_revision: None,
            needs_you_id: None,
            resume_condition: None,
            state: ContinuationState::OutcomeUnknown,
            resolution: None,
            answer: None,
            run_outcome: None,
            receipt: None,
            origin_session: self.session_id.clone(),
            created_at: now,
            updated_at: now,
        });
        record.state = ContinuationState::OutcomeUnknown;
        record.run_outcome = Some("outcome_unknown".to_string());
        record.updated_at = now;
        let handle = record.handle();
        map.insert(key.clone(), record);
        if let Some(profile) = self.profile_dir.as_deref() {
            let rows: Vec<_> = map.values().cloned().collect();
            if let Err(error) = self
                .custody()
                .and_then(|host| super::needs_you_store::save_continuations(&host, profile, &rows))
            {
                if let Some(previous) = previous {
                    map.insert(key, previous);
                } else {
                    map.remove(&key);
                }
                return Err(error);
            }
        }
        log::info!(
            "pane_send: claimed operation={operation_id} actor={}",
            actor.label()
        );
        Ok(PaneSendClaim::Claimed(handle))
    }

    /// Record that the pane-send waiter has ended without executing the send.
    /// The pending human decision stays open, but approval cannot resume this
    /// particular waiter and must not be reported as operation completion.
    pub(crate) fn detach_pane_send_waiter(
        &self,
        owner: &PanePrincipal,
        operation_id: &str,
        request_id: &str,
    ) -> Result<(), String> {
        let _decision = self.decision_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut map = self.continuations.lock().unwrap_or_else(|e| e.into_inner());
            let record = map
                .values_mut()
                .find(|record| {
                    record.actor.pane() == Some(owner)
                        && record.operation_id.as_deref() == Some(operation_id)
                        && record.needs_you_id.as_deref() == Some(request_id)
                })
                .ok_or_else(|| format!("unknown continuation for {request_id}"))?;
            record.state = ContinuationState::Paused;
            record.run_outcome = Some(RunOutcome::RetryRequired.as_str().to_string());
            record.updated_at = self.now_secs();
            if let Some(profile) = self.profile_dir.as_deref() {
                let records = map.values().cloned().collect::<Vec<_>>();
                self.custody().and_then(|host| {
                    super::needs_you_store::save_continuations(&host, profile, &records)
                })?;
            }
        }
        self.run_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id.to_string(), RunOutcome::RetryRequired);
        log::info!("pane_send_approval: waiter detached pending={request_id} retry_required");
        Ok(())
    }

    fn list_continuations(
        &self,
        session_id: Option<&str>,
        pane_id: Option<u64>,
        context_id: Option<u64>,
    ) -> Vec<ContinuationRecord> {
        let mut rows: Vec<ContinuationRecord> = self
            .continuations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|row| {
                session_id.is_none_or(|sid| row.session_id.as_deref() == Some(sid))
                    && pane_id.is_none_or(|pid| row.pane_id == Some(pid))
                    && context_id.is_none_or(|cid| row.context_id == Some(cid))
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then(a.run_id.cmp(&b.run_id))
        });
        rows
    }

    pub fn complete_continuation(
        &self,
        handle: &RunHandle,
        state: ContinuationState,
        receipt: Option<String>,
    ) -> Result<ContinuationRecord, String> {
        self.settle_continuation(handle, state, receipt, None)
    }

    fn settle_continuation(
        &self,
        handle: &RunHandle,
        state: ContinuationState,
        receipt: Option<String>,
        effective_answer: Option<Option<String>>,
    ) -> Result<ContinuationRecord, String> {
        let now = self.now_secs();
        let updated = {
            let mut map = self.continuations.lock().unwrap_or_else(|e| e.into_inner());
            let key = handle.id.clone();
            if !map.get(&key).is_some_and(|row| row.actor == handle.owner) {
                return Err(format!("unknown continuation {}", handle.id));
            }
            let previous = map.get(&key).expect("checked key").clone();
            let entry = map.get_mut(&key).expect("checked key");
            entry.state = state;
            if state == ContinuationState::OutcomeUnknown
                || entry.request_fingerprint.is_some()
                || effective_answer.is_some()
            {
                entry.run_outcome = Some(state.as_str().to_string());
            }
            if let Some(answer) = effective_answer {
                entry.answer = answer;
            }
            if let Some(rcpt) = receipt {
                entry.receipt = Some(rcpt);
            }
            entry.updated_at = now;
            let updated = entry.clone();
            if let Some(profile) = self.profile_dir.as_deref() {
                let records = map.values().cloned().collect::<Vec<_>>();
                if let Err(error) = self.custody().and_then(|host| {
                    super::needs_you_store::save_continuations(&host, profile, &records)
                }) {
                    map.insert(key, previous);
                    return Err(error);
                }
            }
            updated
        };
        // A receipt can include the person's answer to a Claude question.
        log::info!(
            "continuation: completed run_id={} state={}",
            updated.run_id,
            updated.state.as_str()
        );
        Ok(updated)
    }

    fn update_continuation_on_needs_you(
        &self,
        needs_you_id: &str,
        resolution: NeedsYouResolution,
        answer: Option<String>,
        outcome: RunOutcome,
    ) {
        let now = self.now_secs();
        let mut changed = false;
        {
            let mut map = self.continuations.lock().unwrap_or_else(|e| e.into_inner());
            for record in map.values_mut() {
                if record.needs_you_id.as_deref() == Some(needs_you_id) {
                    record.resolution = Some(resolution);
                    if answer.is_some() {
                        record.answer = answer.clone();
                    }
                    let outcome = if resolution == NeedsYouResolution::Retired {
                        RunOutcome::AskGone
                    } else {
                        outcome
                    };
                    record.run_outcome = Some(outcome.as_str().to_string());
                    record.updated_at = now;
                    if outcome == RunOutcome::RetryRequired
                        && resolution == NeedsYouResolution::Approved
                    {
                        record.state = ContinuationState::Paused;
                    } else if outcome == RunOutcome::OutcomeUnknown && record.receipt.is_none() {
                        record.state = ContinuationState::OutcomeUnknown;
                    } else if matches!(
                        resolution,
                        NeedsYouResolution::Denied | NeedsYouResolution::Retired
                    ) {
                        // Retired: the ask went away; nothing was approved.
                        if record.state.is_in_flight() {
                            record.state = ContinuationState::Canceled;
                        }
                    } else if record.state == ContinuationState::WaitingUser {
                        record.state = ContinuationState::Running;
                    }
                    changed = true;
                }
            }
        }
        if changed {
            self.persist_continuations();
        }
    }

    fn persist_continuations(&self) {
        let Some(profile) = self.profile_dir.clone() else {
            return;
        };
        // Keep the snapshot and write serialized with claims/completions so
        // an older snapshot cannot overwrite a durable pre-effect marker.
        let map = self.continuations.lock().unwrap_or_else(|e| e.into_inner());
        let records: Vec<ContinuationRecord> = map.values().cloned().collect();
        if let Err(error) = self
            .custody()
            .and_then(|host| super::needs_you_store::save_continuations(&host, &profile, &records))
        {
            log::error!(
                "needs_you: persist continuations failed for {}: {error}",
                profile.display()
            );
        }
    }

    fn restore_queue(&self) {
        let Some(profile) = self.profile_dir.clone() else {
            return;
        };
        let host = match self.custody() {
            Ok(host) => host,
            Err(error) => {
                log::error!(
                    "needs_you: queue not restored for {}: {error}",
                    profile.display()
                );
                return;
            }
        };
        let mut restored = InstalledQueue::default();
        match super::needs_you_store::load(&host, &profile) {
            super::needs_you_store::LoadedQueue::Empty => {
                log::info!("needs_you: no persisted queue in {}", profile.display());
            }
            super::needs_you_store::LoadedQueue::Items(items) => {
                let count = items.len();
                for item in &items {
                    log::info!("needs_you: restored open item {}", item.id);
                }
                restored = self.install_restored(items);
                log::info!(
                    "needs_you: restored {count} open items from {}",
                    profile.display()
                );
            }
            super::needs_you_store::LoadedQueue::Untrusted(reason) => {
                if super::host_key::is_key_unreadable(&reason) {
                    log::info!(
                        "needs_you: mac key unreadable; left queue in place at {} ({reason})",
                        profile.display()
                    );
                    self.file_keychain_needs_you();
                } else {
                    log::error!(
                        "needs_you: rejected queue in {}: {reason}",
                        profile.display()
                    );
                    if super::needs_you_store::quarantine(&profile).is_some() {
                        self.file_integrity(&reason);
                    } else if super::needs_you_store::queue_file_exists(&profile) {
                        log::error!(
                            "needs_you: left untrusted queue in place at {}",
                            profile.display()
                        );
                        self.file_integrity_memory_only(&reason);
                    } else {
                        self.file_integrity(&reason);
                    }
                }
            }
        }
        if !restored.retired.is_empty() {
            log::info!(
                "needs_you: retired {} ask(s) from a previous host session",
                restored.retired.len()
            );
            // Not under `needs_resolve`/`decision_lock`: the restore runs
            // before the monitor is shared or under the Keychain resolution
            // that holds `needs_resolve`, and these asks never got a pending
            // row, so no decision can race their retirement. It runs before
            // the previous session's continuations load, so it changes none
            // of them; `restore_continuations` settles those.
            self.retire_approvals_locked(restored.retired.clone(), "host_restarted");
        }
        if restored.rebound {
            log::info!("needs_you: recovered pending sender ownership from its live request");
            self.persist_queue();
        }
        self.restore_continuations(&host, &profile, &restored);
    }

    /// Load the previous session's continuations. `restored` names the ids
    /// the journal held open and those this restore retired.
    fn restore_continuations(
        &self,
        host: &super::custody::HostProcess,
        profile: &Path,
        restored: &InstalledQueue,
    ) {
        let loaded = super::needs_you_store::load_continuations(host, profile);
        if loaded.is_empty() {
            return;
        }
        let open_ids = &restored.open;
        let mut dirty = false;
        let mut map = self.continuations.lock().unwrap_or_else(|e| e.into_inner());
        for mut record in loaded {
            if let Some(existing) = map.get_mut(&record.run_id) {
                if let Some(owner) = existing
                    .needs_you_id
                    .as_ref()
                    .and_then(|id| restored.live_senders.get(id))
                    .filter(|owner| matches!(&existing.actor, RecordOwner::Legacy(label) if label == owner.label()))
                {
                    existing.actor = RecordOwner::Pane(owner.clone());
                    dirty = true;
                }
                continue;
            }
            if matches!(record.actor, RecordOwner::Legacy(_)) {
                if let Some(owner) = record
                    .needs_you_id
                    .as_ref()
                    .and_then(|id| restored.live_senders.get(id))
                    .filter(|owner| matches!(&record.actor, RecordOwner::Legacy(label) if label == owner.label()))
                {
                    record.actor = RecordOwner::Pane(owner.clone());
                    dirty = true;
                }
            }
            if record.origin_session != self.session_id && record.receipt.is_none() {
                let waiting_on_restored_open = record
                    .needs_you_id
                    .as_ref()
                    .is_some_and(|ny_id| open_ids.contains(ny_id));
                if waiting_on_restored_open
                    && record.request_fingerprint.is_some()
                    && record.state == ContinuationState::WaitingUser
                {
                    // Pane sends persist OutcomeUnknown before dispatch. An
                    // unclaimed waiting record therefore proves no effect ran;
                    // the old process's waiter is gone, so require exact retry.
                    record.state = ContinuationState::Paused;
                    record.run_outcome = Some(RunOutcome::RetryRequired.as_str().to_string());
                    dirty = true;
                } else if record
                    .needs_you_id
                    .as_ref()
                    .is_some_and(|ny_id| restored.retired.contains(ny_id))
                {
                    // Its ask was retired with the previous host.
                    record.resolution = Some(NeedsYouResolution::Retired);
                    record.run_outcome = Some(RunOutcome::AskGone.as_str().to_string());
                    if record.state.is_in_flight() {
                        record.state = ContinuationState::Canceled;
                    }
                    dirty = true;
                } else if record.state == ContinuationState::Paused
                    && matches!(
                        record.run_outcome.as_deref(),
                        Some("retry_required" | "retry_requires_authorization_check")
                    )
                    && record.resolution == Some(NeedsYouResolution::Approved)
                {
                    // The operation never ran, but ephemeral grants belong to
                    // the previous host; a retry must recheck authorization.
                    record.run_outcome = Some("retry_requires_authorization_check".to_string());
                    dirty = true;
                } else if record.state == ContinuationState::Paused
                    && record.run_outcome.as_deref() == Some("retry_required")
                    && record.resolution.is_none()
                {
                    // An earlier restart paused it before any decision: it
                    // never dispatched and holds no authority, and its exact
                    // retry asks again. Keep it as it is (stint 1624).
                } else if record.state.is_in_flight() && !waiting_on_restored_open {
                    record.state = ContinuationState::OutcomeUnknown;
                    record.run_outcome = Some(RunOutcome::OutcomeUnknown.as_str().to_string());
                    dirty = true;
                } else if waiting_on_restored_open
                    && record.run_outcome.as_deref() != Some("retry_required")
                {
                    record.run_outcome = Some(RunOutcome::OutcomeUnknown.as_str().to_string());
                    dirty = true;
                }
            }
            map.insert(record.run_id.clone(), record);
        }
        drop(map);
        if dirty {
            self.persist_continuations();
        }
    }

    /// Install a restored queue. Nothing read from disk creates a pending
    /// row: an item whose approval changes authority is installed and listed
    /// in `retired` for the caller to retire, whatever the journal says
    /// (stint 1624). An id this session already holds is skipped, so a
    /// reload never reopens what memory resolved.
    fn install_restored(&self, items: Vec<super::needs_you_store::RestoredItem>) -> InstalledQueue {
        let live_senders = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|row| row.tool == "pane.send")
            .filter_map(|row| match row.binding.actor.principal()? {
                super::principal::Principal::Pane(owner) => Some((row.id.clone(), owner.clone())),
                _ => None,
            })
            .collect();
        let mut restored = InstalledQueue {
            live_senders,
            ..InstalledQueue::default()
        };
        let mut needs = self
            .needs_you
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut origins = self
            .origins
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for mut item in items {
            let live_sender = restored.live_senders.get(&item.id);
            if let Some(owner) = live_sender.filter(
                |owner| matches!(&item.actor, RecordOwner::Legacy(label) if label == owner.label()),
            ) {
                item.actor = RecordOwner::Pane(owner.clone());
            }
            if let Some(existing) = needs.get_mut(&item.id) {
                if let Some(owner) = live_sender.filter(|owner| matches!(&existing.actor, RecordOwner::Legacy(label) if label == owner.label())) {
                    existing.actor = RecordOwner::Pane(owner.clone());
                    restored.rebound = true;
                }
                continue;
            }
            restored.open.insert(item.id.clone());
            if (item.kind.mints_authority() && live_sender.is_none())
                || item
                    .details
                    .as_ref()
                    .is_some_and(|details| !details.claude_questions.is_empty())
            {
                restored.retired.push(item.id.clone());
            }
            origins.insert(item.id.clone(), item.origin_session.clone());
            needs.insert(
                item.id.clone(),
                NeedsYouRecord {
                    id: item.id,
                    kind: item.kind,
                    actor: item.actor,
                    resource: item.resource,
                    summary: item.summary,
                    created_at: item.created_at,
                    expires_at: item.expires_at,
                    run_tag: item.run_tag,
                    resolution: None,
                    details: item.details,
                    answer: None,
                ask: None,
                },
            );
        }
        restored
    }

    fn file_integrity(&self, reason: &str) {
        self.file_integrity_memory_only(reason);
        self.persist_queue();
    }

    pub(crate) fn file_integrity_memory_only(&self, reason: &str) {
        // One open queue-integrity notice at a time, however many restarts.
        if self
            .needs_you
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .any(|row| {
                row.resolution.is_none()
                    && row.kind == NeedsYouKind::Integrity
                    && row.resource == "needs-you"
            })
        {
            log::info!("needs_you: queue-integrity notice already open, not re-filing");
            return;
        }
        let id = format!("ny_{}", uuid::Uuid::new_v4());
        let summary = format!(
            "Needs you queue failed its integrity check ({reason}). Stored entries in that file were not loaded."
        );
        log::info!("needs_you: filed {id} kind=integrity");
        self.needs_you
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                id.clone(),
                NeedsYouRecord {
                    id: id.clone(),
                    kind: NeedsYouKind::Integrity,
                    actor: RecordOwner::Host("host".into()),
                    resource: "needs-you".to_string(),
                    summary,
                    created_at: self.now_secs(),
                    expires_at: None,
                    run_tag: Some(format!("integrity:{id}")),
                    resolution: None,
                    details: None,
                    answer: None,
                ask: None,
                },
            );
        self.remember_origin(&id);
    }

    fn persist_queue(&self) {
        let Some(profile) = self.profile_dir.clone() else {
            return;
        };
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let needs = self
            .needs_you
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let origins = self
            .origins
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let mut items = Vec::new();
        for record in needs.values() {
            if record.resolution.is_some() || record.kind == NeedsYouKind::Keychain {
                continue;
            }
            let origin = origins
                .get(&record.id)
                .cloned()
                .unwrap_or_else(|| self.session_id.clone());
            let restored_pending = if record.kind == NeedsYouKind::ApprovalClick {
                let Some(row) = pending.iter().find(|row| row.id == record.id) else {
                    log::error!(
                        "needs_you: skipped persisting approval {} with no pending request",
                        record.id
                    );
                    continue;
                };
                Some(super::needs_you_store::RestoredPending {
                    tool: row.tool.clone(),
                    input_summary: row.ask.summary(),
                    binding: row.binding.clone(),
                })
            } else {
                None
            };
            items.push(super::needs_you_store::RestoredItem {
                id: record.id.clone(),
                kind: record.kind,
                actor: record.actor.clone(),
                resource: record.resource.clone(),
                summary: record.summary.clone(),
                created_at: record.created_at,
                expires_at: record.expires_at,
                run_tag: record.run_tag.clone(),
                origin_session: origin,
                pending: restored_pending,
                details: record.details.clone(),
            });
        }
        if let Err(error) = self
            .custody()
            .and_then(|host| super::needs_you_store::save(&host, &profile, &items))
        {
            log::error!(
                "needs_you: persist failed for {}: {error}",
                profile.display()
            );
        }
    }

    pub fn now_secs(&self) -> i64 {
        #[cfg(test)]
        {
            let over = self.now_override.load(Ordering::SeqCst);
            if over > 0 {
                return over;
            }
        }
        crate::platform::clock::now_secs() as i64
    }

    #[cfg(test)]
    pub fn set_now_for_test(&self, unix_secs: i64) {
        self.now_override.store(unix_secs, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn observe_approval_polls(&self) -> std::sync::mpsc::Receiver<(String, i64)> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.approval_polls.set(tx).unwrap();
        rx
    }

    /// Transition any expired soft grants (`GrantKind::Soft` + `Decision::Allow`
    /// with `expires_at <= now`) back to `Decision::Ask`, clear `expires_at`,
    /// persist `grants.toml`, sync the workspace agent files if present, and
    /// append one `permission-audit.jsonl` row per expired grant.
    pub fn expire_soft_grants(&self) -> usize {
        let now = self.now_secs();
        let due = |record: &GrantRecord| {
            !record.is_legacy_pane_history()
                && record.kind == super::GrantKind::Soft
                && record.decision == Decision::Allow
                && record.expires_at.is_some_and(|exp| now >= exp)
        };
        if !self.store().records().iter().any(due) {
            return 0;
        }
        let (expired, saved) = self.commit_grants("expire_soft_grants", Persist::Always, |rows| {
            let mut expired: Vec<(RecordOwner, String, String, Option<PathBuf>)> = Vec::new();
            for record in rows.iter_mut().filter(|record| due(record)) {
                record.decision = Decision::Ask;
                record.expires_at = None;
                let resource = record
                    .resource_id
                    .clone()
                    .unwrap_or_else(|| record.target_id.clone());
                expired.push((
                    record.owner(),
                    record.grant_id.clone(),
                    resource,
                    record.workspace_root.clone(),
                ));
            }
            expired
        });
        if let Err(unsaved) = saved {
            log::warn!(
                "permission_monitor: {} expired soft grant(s) ask again, but the change was not saved: {unsaved:?}",
                expired.len()
            );
        }
        for (actor, grant_id, resource_id, workspace_root) in &expired {
            if let Some(ws) = workspace_root {
                if let Err(error) = crate::agent::runs::expire_soft_grant_in_workspace(
                    ws,
                    actor.stored_id(),
                    resource_id,
                ) {
                    log::error!(
                        "permission_monitor: sync expired soft grant {grant_id} actor={actor} tool={resource_id} workspace={} failed: {error}",
                        ws.display()
                    );
                }
            }
            let _ = self.audit(&AuditFact {
                kind: "expire".to_string(),
                actor: actor.clone(),
                call_id: String::new(),
                grant_id: grant_id.clone(),
                resource_id: resource_id.clone(),
                args_fingerprint: String::new(),
                operation_id: String::new(),
                decision: "ask".to_string(),
                revision_before: "allow".to_string(),
                revision_after: "ask".to_string(),
            });
            log::info!(
                "permission_monitor: expired soft grant {grant_id} actor={actor} tool={resource_id} -> ask"
            );
        }
        expired.len()
    }

    /// Record a run-only tool grant in memory and audit it. Revoked when the run finishes.
    pub fn record_run_only_grant(
        &self,
        workspace: &Path,
        actor_id: &str,
        run_id: &str,
        tool: &str,
        requester_pane: Option<&PanePrincipal>,
    ) -> Result<String, String> {
        let binding = ExactBinding {
            agent_run: None,
            actor: crate::broker::principal::Principal::agent(actor_id)
                .ok_or("invalid named agent identity")?
                .into(),
            actor_scope: ActorScope::Workspace,
            trust_origin: "host".to_string(),
            workspace_root: crate::platform::path::canonical_or_self(workspace),
            target_type: TargetType::HostTool,
            target_id: tool.to_string(),
            resource_scope: ResourceScope::Workspace,
            resource_id: None,
            args_fingerprint: "scope".to_string(),
            session_id: Some(self.session_id.clone()),
            package_id: "agents".to_string(),
            instance_id: Some(0),
            context_id: Some(0),
            call_id: String::new(),
            operation_id: run_id.to_string(),
        };
        let grant_id = format!("grant_{}", uuid::Uuid::new_v4());
        let mut record = GrantRecord::from_binding(
            &binding,
            Decision::Allow,
            GrantDuration::Session,
            GrantSource::Session,
            &grant_id,
        );
        record.created_at = self.now_secs();
        record.session_id = Some(self.session_id.clone());
        record.args_unbound = true;
        record.bound_operation_id = Some(run_id.to_string());
        record.run_requester_pane = requester_pane.cloned().map(super::RunRequester::Pane);
        record.agent_run_id = Some(run_id.to_owned());
        let owner = record.owner();
        {
            let mut store = self.store();
            store.ensure_owner_active(&owner)?;
            store.record(record);
        }
        self.audit(&AuditFact {
            kind: "grant".to_string(),
            actor: owner,
            call_id: run_id.to_string(),
            grant_id: grant_id.clone(),
            resource_id: tool.to_string(),
            args_fingerprint: "scope".to_string(),
            operation_id: run_id.to_string(),
            decision: "allow_run".to_string(),
            revision_before: String::new(),
            revision_after: String::new(),
        })?;
        log::info!(
            "permission_monitor: granted {grant_id} actor={actor_id} tool={tool} for run={run_id} only"
        );
        Ok(grant_id)
    }

    /// Whether a live, sealed desktop approval is bound to `run_id` for `tool`.
    pub fn run_holds_approval(
        &self,
        workspace: &Path,
        actor_id: &str,
        scope: &super::AgentRunScope,
        tool: &str,
    ) -> bool {
        let workspace = crate::platform::path::canonical_or_self(workspace);
        let now = self.now_secs();
        self.store().records().iter().any(|row| {
            row.bound_run().is_some()
                && row.allows_run(Some(scope))
                && matches!(
                    row.actor.principal(),
                    Some(super::principal::Principal::Agent(_))
                )
                && row.actor.id() == actor_id
                && row.target_id == tool
                && row.decision == Decision::Allow
                && !row.consumed
                && row.workspace_root.as_deref() == Some(workspace.as_path())
                && row.session_id.as_deref() == Some(self.session_id.as_str())
                && row.expires_at.is_none_or(|expiry| now < expiry)
        })
    }

    /// Record a pane-lifetime tool grant (`GrantDuration::Session`)
    /// for `pane_id` in the current host session, and audit it.
    pub fn record_pane_session_grant(
        &self,
        workspace: &Path,
        owner: &PanePrincipal,
        tool: &str,
    ) -> Result<String, String> {
        let pane_id = owner.number();
        let pane_tag = owner.actor_id().to_owned();
        let binding = ExactBinding {
            agent_run: None,
            actor: crate::broker::principal::Principal::Pane(owner.clone()).into(),
            actor_scope: ActorScope::Workspace,
            trust_origin: "host".to_string(),
            workspace_root: crate::platform::path::canonical_or_self(workspace),
            target_type: TargetType::HostTool,
            target_id: tool.to_string(),
            resource_scope: ResourceScope::Pane,
            resource_id: Some(pane_tag.clone()),
            args_fingerprint: "scope".to_string(),
            session_id: Some(self.session_id.clone()),
            package_id: "agents".to_string(),
            instance_id: Some(pane_id),
            context_id: Some(0),
            call_id: String::new(),
            operation_id: pane_tag.clone(),
        };
        let grant_id = format!("grant_{}", uuid::Uuid::new_v4());
        let mut record = GrantRecord::from_binding(
            &binding,
            Decision::Allow,
            GrantDuration::Session,
            GrantSource::Session,
            &grant_id,
        );
        record.created_at = self.now_secs();
        record.session_id = Some(self.session_id.clone());
        record.args_unbound = true;
        record.bound_operation_id = Some(pane_tag.clone());
        {
            let mut store = self.store();
            store.ensure_owner_active(&record.owner())?;
            store.record(record);
        }
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.audit(&AuditFact {
            kind: "grant".to_string(),
            actor: RecordOwner::Pane(owner.clone()),
            call_id: pane_tag.clone(),
            grant_id: grant_id.clone(),
            resource_id: tool.to_string(),
            args_fingerprint: "scope".to_string(),
            operation_id: pane_tag,
            decision: "allow_session".to_string(),
            revision_before: String::new(),
            revision_after: String::new(),
        })?;
        log::info!(
            "permission_monitor: granted {grant_id} actor=pane:{pane_id} tool={tool} for pane={pane_id} session={}",
            self.session_id
        );
        Ok(grant_id)
    }

    /// Revoke any in-memory grants bound to `run_id` when that run finishes.
    pub fn revoke_run_grants(&self, run_id: &str) -> usize {
        let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        let ours = |row: &GrantRecord| row.bound_run() == Some(run_id);
        if !self.store().records().iter().any(ours) {
            return 0;
        }
        let revoke = self.revoke_audited(
            "revoke_run_grants",
            Persist::WhenWidening,
            ("", run_id),
            ours,
            |_| None,
        );
        if let Some(problem) = revoke.problem(run_id) {
            log::error!("permission_monitor: run {run_id} finished: {problem}");
        }
        let removed = match &revoke.saved {
            Ok(()) => revoke.removed,
            Err(unsaved) => unsaved.removed,
        };
        if removed > 0 {
            log::info!(
                "permission_monitor: revoked {removed} run-scoped grant(s) for finished run {run_id}"
            );
        }
        removed
    }

    /// Record use before execution. Failure denies the call. Revoke that wins
    /// the admission lock first makes this return `Err`.
    pub fn note_use(
        &self,
        actor: &RecordOwner,
        call_id: &str,
        grant_id: &str,
        fingerprint: &str,
        resource: &str,
        operation_id: &str,
    ) -> Result<(), String> {
        self.record_grant_use(
            actor,
            None,
            call_id,
            grant_id,
            fingerprint,
            resource,
            operation_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_run_use(
        &self,
        subject: &RecordOwner,
        run: &super::AgentRunScope,
        call_id: &str,
        grant_id: &str,
        fingerprint: &str,
        resource: &str,
        operation_id: &str,
    ) -> Result<(), String> {
        self.record_grant_use(
            subject,
            Some(run),
            call_id,
            grant_id,
            fingerprint,
            resource,
            operation_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_grant_use(
        &self,
        subject: &RecordOwner,
        run: Option<&super::AgentRunScope>,
        call_id: &str,
        grant_id: &str,
        fingerprint: &str,
        resource: &str,
        operation_id: &str,
    ) -> Result<(), String> {
        let actor = run.map_or(subject, |run| &run.requester);
        let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        let epoch = self.epoch.load(Ordering::SeqCst);
        if epoch == 0 {
            return Err("permission monitor epoch is unset".to_string());
        }
        let alive = self.store().records().iter().any(|record| {
            record.grant_id == grant_id
                && record.decision == Decision::Allow
                && record.actor.owner() == *subject
                && record.allows_run(run)
                && !matches!(actor, RecordOwner::Legacy(_))
        });
        if grant_id.is_empty() || !alive {
            return Err("grant revoked".to_string());
        }
        self.audit_locked(&AuditFact {
            kind: "use".to_string(),
            actor: actor.clone(),
            call_id: call_id.to_string(),
            grant_id: grant_id.to_string(),
            resource_id: resource.to_string(),
            args_fingerprint: fingerprint.to_string(),
            operation_id: operation_id.to_string(),
            decision: "use".to_string(),
            revision_before: String::new(),
            revision_after: String::new(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn note_outcome(
        &self,
        run: Option<&RunHandle>,
        actor: &RecordOwner,
        call_id: &str,
        grant_id: &str,
        fingerprint: &str,
        resource: &str,
        operation_id: &str,
        decision: &str,
        revision_before: &str,
        revision_after: &str,
    ) -> Result<(), String> {
        if run.is_some_and(|handle| handle.owner != *actor) {
            return Err("outcome owner does not match the admitted run".into());
        }
        let audited = self.audit(&AuditFact {
            kind: "outcome".to_string(),
            actor: actor.clone(),
            call_id: call_id.to_string(),
            grant_id: grant_id.to_string(),
            resource_id: resource.to_string(),
            args_fingerprint: fingerprint.to_string(),
            operation_id: operation_id.to_string(),
            decision: decision.to_string(),
            revision_before: revision_before.to_string(),
            revision_after: revision_after.to_string(),
        });
        if let Some(handle) = run {
            audited?;
            let state = match decision {
                "ok" => ContinuationState::Completed,
                RESULT_WITHHELD | "outcome_unknown" => ContinuationState::OutcomeUnknown,
                _ => ContinuationState::Failed,
            };
            let receipt = format!("call_id={call_id};grant_id={grant_id};decision={decision}");
            let receipt = Some(if decision == RESULT_WITHHELD {
                receipt
            } else {
                format!("{receipt};rev_before={revision_before};rev_after={revision_after}")
            });
            self.complete_continuation(handle, state, receipt)?;
            return Ok(());
        }
        audited
    }

    pub fn consume_once(&self, grant_id: &str, operation_id: Option<&str>) {
        let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        let mut store = self.store();
        if let Some(record) = store
            .records_mut()
            .iter_mut()
            .find(|record| record.grant_id == grant_id && record.duration == GrantDuration::Once)
        {
            record.consumed = true;
            record.bound_operation_id = operation_id.map(str::to_string);
            log::info!("permission_monitor: consumed once-grant {grant_id}");
        }
    }

    pub(crate) fn record_delegated_scope_allow(
        &self,
        binding: &ExactBinding,
        kind: super::GrantKind,
        expires_at: Option<i64>,
        duration: GrantDuration,
        bound_run: Option<&str>,
        requester: Option<&PanePrincipal>,
    ) {
        let grant_id = format!("grant_{}", uuid::Uuid::new_v4());
        let mut record = GrantRecord::from_binding(
            binding,
            Decision::Allow,
            duration,
            GrantSource::Delegated,
            &grant_id,
        );
        record.created_at = self.now_secs();
        record.args_unbound = true;
        if duration == GrantDuration::Session {
            record.session_id = Some(self.session_id().to_string());
        }
        record.kind = kind;
        record.expires_at = expires_at;
        record.agent_run_id = bound_run.map(str::to_string);
        record.run_requester_pane = bound_run
            .and(requester)
            .cloned()
            .map(super::RunRequester::Pane);

        let store = self.store();
        let accepted = store.accepts(&record, None);
        let ((), saved) = self.commit_held(
            store,
            "record_delegated_scope_allow",
            Persist::Always,
            |rows| {
                rows.retain(|existing| {
                    !(existing.actor.kind() == ActorType::Agent
                        && existing.actor.id() == binding.actor.id()
                        && existing.workspace_root.as_deref()
                            == Some(binding.workspace_root.as_path())
                        && existing.target_id == binding.target_id
                        && existing.bound_run().is_none()
                        && bound_run.is_none())
                });
                if accepted {
                    insert_row(rows, record);
                }
            },
        );
        if let Err(unsaved) = saved {
            log::error!(
                "permission_monitor: delegated allow {grant_id} for {} was not saved: {unsaved:?}",
                binding.target_id
            );
        }
    }

    pub(crate) fn record_change_accept(&self, binding: &ExactBinding, grant_id: &str) {
        let record = GrantRecord::from_binding(
            binding,
            Decision::Allow,
            GrantDuration::Once,
            GrantSource::Delegated,
            grant_id,
        );
        self.store().record(record);
        self.store().save();
    }

    pub(crate) fn record_child_lifecycle_allow(
        &self,
        parent: &PanePrincipal,
        child_pane_id: u64,
        workspace_root: &Path,
    ) {
        let target = format!(
            "{}::{}",
            crate::host::pane_lifecycle::PUBLISHER,
            crate::host::pane_lifecycle::STREAM
        );
        let mut grant = GrantRecord::event_stream_allow(
            &super::principal::Principal::Pane(parent.clone()),
            ActorScope::User,
            &target,
            workspace_root,
            GrantDuration::Session,
            GrantSource::Session,
            Some(self.session_id().to_owned()),
        );
        grant.resource_scope = ResourceScope::Pane;
        grant.resource_id = Some(child_pane_id.to_string());
        self.store().record(grant);
    }

    pub(crate) fn save_event_grants(
        &self,
        principal: &super::principal::Principal,
        workspace_root: &Path,
        targets: &[String],
        duration: GrantDuration,
        evidence: CoveredDecision<'_>,
    ) -> Result<(), String> {
        let records = targets
            .iter()
            .map(|target| {
                GrantRecord::event_stream_allow(
                    principal,
                    ActorScope::User,
                    target,
                    workspace_root,
                    duration,
                    GrantSource::User,
                    (duration == GrantDuration::Session).then(|| self.session_id().to_owned()),
                )
            })
            .collect();
        self.store()
            .save_decisions("save_event_grants", records, evidence)
    }

    pub(crate) fn write_assistant_grant(
        &self,
        workspace: &Path,
        write: AssistantGrantWrite<'_, '_>,
        save: AssistantGrantSave,
    ) -> Result<(), AssistantUnsaved> {
        let evidence = write.evidence;
        let Some(record) = self.assistant_row(workspace, write) else {
            return Ok(());
        };
        let store = self.store();
        if !store.accepts(&record, evidence) {
            return Ok(());
        }
        let persist = match save {
            AssistantGrantSave::Live => Persist::WhenWidening,
            AssistantGrantSave::Required => Persist::for_rows(std::slice::from_ref(&record)),
        };
        let done = match record.decision {
            Decision::Allow => "Allowed",
            Decision::Ask => "Set to ask",
            Decision::Deny => "Denied",
        };
        let ((), saved) = self.commit_held(store, "write_assistant_grant", persist, |rows| {
            insert_row(rows, record);
        });
        saved.map_err(|unsaved| {
            let message = unsaved.message(done);
            log::error!("assistant: {message}");
            AssistantUnsaved {
                message,
                live: unsaved.live,
            }
        })
    }

    fn assistant_row(
        &self,
        workspace: &Path,
        write: AssistantGrantWrite<'_, '_>,
    ) -> Option<GrantRecord> {
        let Some(principal) = super::principal::Principal::agent(write.actor_id) else {
            log::error!(
                "assistant: refused grant for reserved identity {}",
                write.actor_id
            );
            return None;
        };
        let workspace = crate::platform::path::canonical_or_self(workspace);
        Some(if write.target_type == TargetType::PluginEventStream {
            let mut record = GrantRecord::event_stream_allow(
                &principal,
                ActorScope::User,
                write.target,
                &workspace,
                write.duration,
                write.source,
                (write.duration == GrantDuration::Session).then(|| self.session_id().to_owned()),
            );
            record.decision = write.decision;
            record
        } else {
            GrantRecord {
                actor: principal.into(),
                actor_scope: write.actor_scope,
                workspace_root: Some(workspace),
                target_type: write.target_type,
                target_id: write.target.to_string(),
                resource_scope: ResourceScope::Workspace,
                resource_id: None,
                decision: write.decision,
                duration: write.duration,
                source: write.source,
                created_at: crate::platform::clock::now_secs() as i64,
                expires_at: None,
                ..GrantRecord::unbound()
            }
        })
    }

    pub(crate) fn revoke_assistant_grants(
        &self,
        actor_id: &str,
        target_id: &str,
        unsubscribe: impl FnOnce() -> usize,
    ) -> AssistantRevoke {
        let names = |row: &GrantRecord| {
            row.actor.kind() == ActorType::Agent
                && row.actor.id() == actor_id
                && row.target_id == target_id
        };
        let revoke = {
            let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
            self.holds_or_owes(names).then(|| {
                self.revoke_audited(
                    "revoke_assistant_grants",
                    Persist::Always,
                    ("", target_id),
                    names,
                    |_| None,
                )
            })
        };
        let unsubscribed = unsubscribe();
        let Some(revoke) = revoke else {
            return AssistantRevoke {
                removed: 0,
                unsubscribed,
                kept: 0,
                owed: false,
                error: None,
            };
        };
        let error = revoke.problem(target_id);
        if let Some(error) = &error {
            log::error!("permission_monitor: {error}");
        }
        let (removed, owed) = match &revoke.saved {
            Ok(()) => (revoke.removed, false),
            Err(unsaved) => (unsaved.removed, unsaved.owed),
        };
        AssistantRevoke {
            removed,
            unsubscribed,
            kept: revoke.removed - removed + revoke.unrecorded,
            owed,
            error,
        }
    }

    /// Whether a revoke has anything to do: a row it names is live, or an
    /// earlier narrowing still has to reach the disk.
    fn holds_or_owes(&self, names: impl Fn(&GrantRecord) -> bool) -> bool {
        let store = self.store();
        store.unsaved || store.records().iter().any(names)
    }

    /// Commit one mutation and advance the monitor epoch if it went live.
    pub(super) fn commit_grants<T>(
        &self,
        mutation: &'static str,
        persist: Persist,
        change: impl FnOnce(&mut Vec<GrantRecord>) -> T,
    ) -> (T, Result<(), Unsaved>) {
        self.commit_held(self.store(), mutation, persist, change)
    }

    /// [`Self::commit_grants`] under the guard that checked the rows.
    pub(super) fn commit_held<T>(
        &self,
        mut store: std::sync::MutexGuard<'_, GrantStore>,
        mutation: &'static str,
        persist: Persist,
        change: impl FnOnce(&mut Vec<GrantRecord>) -> T,
    ) -> (T, Result<(), Unsaved>) {
        let (out, saved) = store.commit_rows(mutation, persist, change);
        if saved
            .as_ref()
            .map_or_else(|unsaved| unsaved.live, |()| true)
        {
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
        (out, saved)
    }

    /// Revoke under the admission lock so a commit that has not entered yet
    /// observes the removal. `revoke` and `reset` on the permissions monitor
    /// call this. It does not grant.
    pub fn revoke_grant_id(&self, grant_id: &str) -> Result<bool, String> {
        let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        self.revoke_locked(grant_id)
    }

    #[cfg(test)]
    pub fn revoke_while_held(
        &self,
        _hold: &std::sync::MutexGuard<'_, ()>,
        grant_id: &str,
    ) -> Result<bool, String> {
        self.revoke_locked(grant_id)
    }

    /// `Ok(true)` when the grant was removed, recorded, and nothing about the
    /// removal is left to save. A removed allow stays removed when the audit
    /// append or the save fails, and the error says so; a block whose removal
    /// cannot be recorded or saved stands. An id shared by both gets both
    /// (stints 1716, 1288).
    fn revoke_locked(&self, grant_id: &str) -> Result<bool, String> {
        let names = |row: &GrantRecord| row.grant_id == grant_id;
        if !self.holds_or_owes(names) {
            return Ok(false);
        }
        let revoke = self.revoke_audited(
            "revoke_grant_id",
            Persist::Always,
            (grant_id, ""),
            names,
            super::secret_folder::removed_block,
        );
        match revoke.problem(grant_id) {
            None => Ok(revoke.actor.is_some()),
            Some(message) => {
                log::error!("permission_monitor: {message}");
                Err(message)
            }
        }
    }

    /// Revoke the rows `names` picks, under the admission lock. The `revoked`
    /// row is appended first: an Allow goes whatever the append did, a block
    /// (Deny or Ask) goes only once its row is written, and the commit is
    /// sealed either way. `replace` adds a row in place of one that went.
    /// The audit log is evidence; it never keeps an Allow live (stint 1288).
    fn revoke_audited(
        &self,
        mutation: &'static str,
        persist: Persist,
        (grant_id, resource_id): (&str, &str),
        names: impl Fn(&GrantRecord) -> bool,
        replace: fn(&GrantRecord) -> Option<GrantRecord>,
    ) -> Revoked {
        let actor = self
            .store()
            .records()
            .iter()
            .find(|row| names(row))
            .map(GrantRecord::owner);
        let fact = |actor: &RecordOwner, decision: &str| AuditFact {
            kind: "revoke".to_string(),
            actor: actor.clone(),
            call_id: String::new(),
            grant_id: grant_id.to_string(),
            resource_id: resource_id.to_string(),
            args_fingerprint: String::new(),
            operation_id: String::new(),
            decision: decision.to_string(),
            revision_before: String::new(),
            revision_after: String::new(),
        };
        let audited = actor
            .as_ref()
            .map_or(Ok(()), |actor| self.audit_locked(&fact(actor, "revoked")));
        let recorded = audited.is_ok();
        if recorded && actor.is_some() {
            log::info!("permission_monitor: revoked {grant_id}{resource_id}");
        }
        let (removed, saved) = self.commit_grants(mutation, persist, |rows| {
            let gone: Vec<_> = rows
                .extract_if(.., |row| {
                    names(row) && (recorded || row.decision == Decision::Allow)
                })
                .collect();
            for row in gone.iter().filter_map(replace) {
                insert_row(rows, row);
            }
            gone.len()
        });
        let unrecorded = if recorded {
            0
        } else {
            self.store()
                .records()
                .iter()
                .filter(|row| names(row))
                .count()
        };
        let revoke = Revoked {
            actor,
            removed,
            unrecorded,
            audited,
            saved,
        };
        // One fact for what went before it could be saved, one for what stands.
        let went = revoke
            .saved
            .as_ref()
            .is_err_and(|unsaved| unsaved.removed > 0 && unsaved.owed)
            .then_some("revoked_not_saved");
        let stands = (revoke.unrecorded > 0
            || revoke.saved.as_ref().is_err_and(|unsaved| unsaved.withheld))
        .then_some("not_revoked");
        if let Some(actor) = &revoke.actor {
            for decision in [went, stands].into_iter().flatten() {
                if let Err(error) = self.audit_locked(&fact(actor, decision)) {
                    log::error!(
                        "permission_monitor: could not record {decision} for {mutation} {grant_id}{resource_id}: {error}"
                    );
                }
                log::info!("permission_monitor: {decision} {grant_id}{resource_id}");
            }
        }
        revoke
    }

    /// Live inventory: durable grants and denies, session and one-shot grants
    /// still in memory, and asks waiting on a person. One list, no second store.
    fn list_entries(&self) -> Vec<PermissionEntry> {
        self.expire_soft_grants();
        let now = self.now_secs();
        let mut entries = Vec::new();
        {
            let store = self.store();
            let uses = self
                .outstanding_tool_uses
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (index, record) in store.records().iter().enumerate() {
                if record.is_legacy_pane_history() {
                    let mut entry = entry_from_record(record);
                    entry.kind = "history".into();
                    entry.summary = format!("Legacy grant (inactive): {}", entry.summary);
                    if entry.id.is_empty() {
                        entry.id = format!("legacy-history-{index}");
                    }
                    entries.push(entry);
                    continue;
                }
                let spent = record.duration == GrantDuration::Once && record.consumed;
                let in_use = spent
                    && uses
                        .get(&record.grant_id)
                        .is_some_and(|use_id| record.bound_operation_id.as_ref() == Some(use_id));
                if spent && !in_use {
                    continue;
                }
                if !in_use && record.expires_at.is_some_and(|expires| now >= expires) {
                    continue;
                }
                if record.duration == GrantDuration::Session
                    && record.session_id.as_deref() != Some(self.session_id.as_str())
                {
                    continue;
                }
                if record.grant_id.is_empty() {
                    continue;
                }
                let mut entry = entry_from_record(record);
                if in_use {
                    entry.kind = "in use".into();
                    entry.summary.push_str(" (in use)");
                }
                entries.push(entry);
            }
        }
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for row in pending.iter() {
            entries.push(entry_from_pending(row));
        }
        drop(pending);
        entries.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        entries
    }

    /// Persist one capability id (manifest capability or raw WASM import).
    pub(crate) fn grant_capability_id(
        &self,
        _decision: CoveredDecision<'_>,
        plugin_id: &str,
        package: &str,
        workspace_root: &Path,
        capability_id: &str,
        decision: Decision,
    ) -> Result<(), String> {
        let source = GrantSource::User;
        let ((), saved) = self.commit_grants("grant_capability_id", Persist::Always, |rows| {
            upsert_capability_row(
                rows,
                plugin_id,
                package,
                workspace_root,
                capability_id,
                decision,
                source,
            );
        });
        saved.map_err(|unsaved| unsaved.message("Denied"))?;
        log::info!(
            "permission_monitor: stored capability {capability_id} for {plugin_id} = {} ({source:?})",
            decision.as_str()
        );
        Ok(())
    }

    /// Store a remembered plugin-wide allow for a plugin consent capability,
    /// the same record "Always allow" on its ask stores (stint 1489): exact,
    /// bound to `resource_id` (the `net.http` host scope), 30 days. Scenes and
    /// tests use it to start with the capability granted. A save
    /// failure stores nothing and is returned.
    #[cfg(test)]
    pub fn remember_plugin_capability(
        &self,
        plugin_id: &str,
        package: &str,
        workspace_root: &Path,
        capability_id: &str,
        resource_id: Option<String>,
    ) -> Result<String, String> {
        let binding = ExactBinding {
            agent_run: None,
            actor: crate::broker::principal::Principal::plugin(plugin_id, None).into(),
            actor_scope: ActorScope::User,
            trust_origin: "host".to_string(),
            workspace_root: workspace_root.to_path_buf(),
            target_type: TargetType::Capability,
            target_id: capability_id.to_string(),
            resource_scope: ResourceScope::Workspace,
            resource_id,
            args_fingerprint: String::new(),
            session_id: None,
            package_id: package.to_string(),
            instance_id: None,
            context_id: None,
            call_id: String::new(),
            operation_id: String::new(),
        };
        let grant_id = format!("grant_{}", uuid::Uuid::new_v4());
        let mut record = GrantRecord::from_binding(
            &binding,
            Decision::Allow,
            GrantDuration::Always,
            GrantSource::User,
            &grant_id,
        );
        record.args_unbound = true;
        record.expires_at = Some(self.now_secs() + ALWAYS_TTL_SECS);
        let ((), saved) =
            self.commit_grants("remember_plugin_capability", Persist::Always, |rows| {
                insert_row(rows, record);
            });
        saved.map_err(|unsaved| unsaved.message("Allowed"))?;
        log::info!("permission_monitor: remembered {capability_id} for {plugin_id} as {grant_id}");
        Ok(grant_id)
    }

    /// [`Self::plan_plugin_permissions`] committed at once, for tests of the
    /// launch set. Launches commit only after their guest starts.
    #[cfg(test)]
    pub fn materialize_plugin_permissions(
        &self,
        plugin: &super::principal::PluginInstance,
        package: &str,
        workspace_root: &Path,
        declared: &std::collections::HashSet<crate::app::permissions::Capability>,
        allowed_hosts: Vec<String>,
    ) -> crate::app::permissions::PluginPermissions {
        let (permissions, mint) =
            self.plan_plugin_permissions(plugin, package, workspace_root, declared, allowed_hosts);
        if let Err(error) = self.commit_capability_mint(mint) {
            log::error!("permission_monitor: {error}");
        }
        permissions
    }

    /// Turn declared capabilities into a [`PluginPermissions`] set without
    /// writing. Non-sensitive capabilities with no stored decision are granted
    /// and come back as a [`CapabilityMint`] for the caller to commit once the
    /// guest has started, so a failed start leaves no rows (stint 1733).
    /// Sensitive capabilities stay withheld until a human grant exists.
    pub fn plan_plugin_permissions(
        &self,
        plugin: &super::principal::PluginInstance,
        package: &str,
        workspace_root: &Path,
        declared: &std::collections::HashSet<crate::app::permissions::Capability>,
        allowed_hosts: Vec<String>,
    ) -> (crate::app::permissions::PluginPermissions, CapabilityMint) {
        let ids: Vec<String> = declared
            .iter()
            .map(|cap| cap.as_str().to_string())
            .collect();
        let (granted, blocked, mint) =
            self.plan_capability_ids(plugin, package, workspace_root, &ids);
        let mut capabilities = std::collections::HashSet::new();
        let mut blocked_caps = std::collections::HashSet::new();
        for id in granted {
            if let Ok(cap) = crate::app::permissions::Capability::try_from(id.as_str()) {
                capabilities.insert(cap);
            }
        }
        for id in blocked {
            if let Ok(cap) = crate::app::permissions::Capability::try_from(id.as_str()) {
                blocked_caps.insert(cap);
            }
        }
        let permissions = crate::app::permissions::PluginPermissions {
            capabilities,
            blocked: blocked_caps,
            is_builtin: false,
            allowed_hosts,
        };
        (permissions, mint)
    }

    /// Raw WASM capability ids, same auto-grant rule as manifest capabilities.
    pub fn materialize_wasm_sets(
        &self,
        plugin: &super::principal::PluginInstance,
        package: &str,
        workspace_root: &Path,
        declared: &std::collections::HashSet<String>,
    ) -> (
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
    ) {
        let (granted, blocked, mint) =
            self.plan_wasm_sets(plugin, package, workspace_root, declared);
        if let Err(error) = self.commit_capability_mint(mint) {
            log::error!("permission_monitor: {error}");
        }
        (granted, blocked)
    }

    /// [`Self::materialize_wasm_sets`] without writing; see
    /// [`Self::plan_plugin_permissions`].
    pub fn plan_wasm_sets(
        &self,
        plugin: &super::principal::PluginInstance,
        package: &str,
        workspace_root: &Path,
        declared: &std::collections::HashSet<String>,
    ) -> (
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
        CapabilityMint,
    ) {
        let ids: Vec<String> = declared.iter().cloned().collect();
        let (granted, blocked, mint) =
            self.plan_capability_ids(plugin, package, workspace_root, &ids);
        (
            granted.into_iter().collect(),
            blocked.into_iter().collect(),
            mint,
        )
    }

    /// Whether a standing denial (or an explicit ask) withholds `capability_id`
    /// from a plugin that declares it: the launch rule, read live. For the
    /// capabilities that are implicit when declared (stint 1238).
    pub(crate) fn withholds_capability(
        &self,
        plugin_id: &str,
        package: &str,
        workspace_root: &Path,
        capability_id: &str,
    ) -> bool {
        matches!(
            self.capability_decision(plugin_id, package, workspace_root, capability_id),
            Some(Decision::Deny | Decision::Ask)
        )
    }

    /// The standing decision on `capability_id` for a plugin's `package` in
    /// its workspace, read from the live store at the moment of use: the launch
    /// rule, so a revoke or reset reaches an open pane (stint 1238 slice 5).
    pub(crate) fn capability_decision(
        &self,
        plugin_id: &str,
        package: &str,
        workspace_root: &Path,
        capability_id: &str,
    ) -> Option<Decision> {
        let ws = crate::platform::path::canonical_or_self(workspace_root);
        let now = self.now_secs();
        stored_capability_decision(
            self.store().records(),
            plugin_id,
            package,
            &ws,
            capability_id,
            now,
        )
    }

    /// Every standing plugin capability row as `(plugin_id, workspace,
    /// capability_id, decision)`: the rows [`Self::capability_decision`]
    /// reads. For the `ListPermissions` inventory.
    pub(crate) fn standing_capability_rows(&self) -> Vec<(String, String, String, Decision)> {
        let now = self.now_secs();
        self.store()
            .records()
            .iter()
            .filter(|record| {
                record.actor.kind() == ActorType::Plugin
                    && record.target_type == TargetType::Capability
                    && record.expires_at.is_none_or(|expires| now < expires)
                    && (record.binding_schema < 1 || record.decision == Decision::Deny)
            })
            .filter_map(|record| {
                Some((
                    record.actor.id().to_string(),
                    record.workspace_root.as_ref()?.display().to_string(),
                    record.target_id.clone(),
                    record.decision,
                ))
            })
            .collect()
    }

    /// Write the rows `mint` planned: each capability still undecided is
    /// allowed for the plugin in its workspace. A decision stored since the
    /// plan stands. A failed save writes none of them.
    pub fn commit_capability_mint(&self, mint: CapabilityMint) -> Result<(), String> {
        let principal = super::principal::Principal::Plugin(mint.plugin.clone());
        let plugin_id = mint.plugin.plugin_id.as_str();
        let package = mint.package.as_str();
        let ws = crate::platform::path::canonical_or_self(&mint.workspace_root);
        let now = self.now_secs();
        let undecided = |rows: &[GrantRecord], capability_id: &str| {
            stored_capability_decision(rows, plugin_id, package, &ws, capability_id, now)
                .is_none()
        };
        {
            let store = self.store();
            if !mint
                .capability_ids
                .iter()
                .any(|id| undecided(store.records(), id))
            {
                return Ok(());
            }
        }
        let (minted, saved) =
            self.commit_grants("commit_capability_mint", Persist::Always, |rows| {
                let mut minted = Vec::new();
                for capability_id in &mint.capability_ids {
                    if undecided(rows, capability_id) {
                        upsert_capability_row(
                            rows,
                            plugin_id,
                            package,
                            &mint.workspace_root,
                            capability_id,
                            Decision::Allow,
                            GrantSource::Workspace,
                        );
                        minted.push(capability_id);
                    }
                }
                minted
            });
        saved.map_err(|unsaved| {
            format!(
                "{} capability row(s) for {plugin_id}: {}",
                minted.len(),
                unsaved.message("Allowed")
            )
        })?;
        for capability_id in minted {
            super::principal::AdmissionTrace {
                principal: &principal,
                effect: capability_id,
                resource_class: "capability",
                decision: "allow",
                mechanism: "manifest_mint",
                call_id: "",
                outcome_ref: "",
            }
            .emit();
        }
        Ok(())
    }

    /// The launch set for `declared` from stored rows, without writing:
    /// granted, blocked, and the non-sensitive capabilities with no stored
    /// decision, granted here and minted by [`Self::commit_capability_mint`].
    fn plan_capability_ids(
        &self,
        plugin: &super::principal::PluginInstance,
        package: &str,
        workspace_root: &Path,
        declared: &[String],
    ) -> (
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
        CapabilityMint,
    ) {
        let plugin_id = plugin.plugin_id.as_str();
        let principal = super::principal::Principal::Plugin(plugin.clone());
        let trace = |capability_id: &str, decision: &str, mechanism: &str| {
            super::principal::AdmissionTrace {
                principal: &principal,
                effect: capability_id,
                resource_class: "capability",
                decision,
                mechanism,
                call_id: "",
                outcome_ref: "",
            }
            .emit();
        };
        let ws = crate::platform::path::canonical_or_self(workspace_root);
        let now = self.now_secs();
        let mut granted = std::collections::HashSet::new();
        let mut blocked = std::collections::HashSet::new();
        let mut mint = CapabilityMint {
            plugin: plugin.clone(),
            package: package.to_string(),
            workspace_root: workspace_root.to_path_buf(),
            capability_ids: Vec::new(),
        };
        let store = self.store();
        for capability_id in declared {
            match stored_capability_decision(
                store.records(),
                plugin_id,
                package,
                &ws,
                capability_id,
                now,
            ) {
                Some(Decision::Deny) => {
                    trace(capability_id, "deny", "launch_row");
                    blocked.insert(capability_id.clone());
                }
                Some(Decision::Allow) => {
                    trace(capability_id, "allow", "launch_row");
                    granted.insert(capability_id.clone());
                }
                Some(Decision::Ask) => trace(capability_id, "ask", "launch_row"),
                None if declared_capability_needs_click(capability_id) => {
                    trace(capability_id, "ask", "withheld_sensitive");
                }
                None => {
                    granted.insert(capability_id.clone());
                    mint.capability_ids.push(capability_id.clone());
                }
            }
        }
        let declared_set: std::collections::HashSet<&str> =
            declared.iter().map(String::as_str).collect();
        let extras: Vec<(String, Decision)> = store
            .records()
            .iter()
            .filter(|record| {
                record.actor.kind() == ActorType::Plugin
                    && record.actor.id() == plugin_id
                    && record.target_type == TargetType::Capability
                    && record.workspace_root.as_deref() == Some(ws.as_path())
                    && !declared_set.contains(record.target_id.as_str())
                    && record.expires_at.is_none_or(|expires| now < expires)
                    && (record.binding_schema < 1 || record.decision == Decision::Deny)
                    && record.binds_package(package)
            })
            .map(|record| (record.target_id.clone(), record.decision))
            .collect();
        for (capability_id, decision) in extras {
            trace(&capability_id, decision.as_str(), "undeclared_launch_row");
            match decision {
                Decision::Allow => {
                    granted.insert(capability_id);
                }
                Decision::Deny => {
                    blocked.insert(capability_id);
                }
                Decision::Ask => {}
            }
        }
        (granted, blocked, mint)
    }

    /// `reset` and `allow` widen. An agent files Needs you and changes nothing.
    /// `revoke` narrows and runs from any caller.
    pub fn mutate_entry(
        &self,
        id: &str,
        action: &str,
        caller: &PermissionCaller,
    ) -> PermissionMutation {
        self.mutate_entry_for(id, action, caller, None)
    }

    /// [`Self::mutate_entry`] with the duration an `allow` request asks for.
    pub fn mutate_entry_for(
        &self,
        id: &str,
        action: &str,
        caller: &PermissionCaller,
        requested: Option<ApprovalChoice>,
    ) -> PermissionMutation {
        // Held across the mutation: the expiry sweep also takes
        // `needs_resolve`, and retires what a mutation removed only once
        // the mutation has audited it.
        let outcome = {
            let _mutating = self.needs_resolve.lock().unwrap_or_else(|e| e.into_inner());
            self.mutate_entry_inner(id, action, caller, requested)
        };
        // Retire what this removed only now, from settled state.
        self.drain_retirements();
        outcome
    }

    fn mutate_entry_inner(
        &self,
        id: &str,
        action: &str,
        caller: &PermissionCaller,
        requested: Option<ApprovalChoice>,
    ) -> PermissionMutation {
        let action = action.trim();
        if !matches!(action, "reset" | "allow" | "revoke") {
            return PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error: "action must be reset, allow, or revoke".to_string(),
            };
        }
        let widening = matches!(action, "reset" | "allow");
        if let RecordOwner::Pane(_) = &caller.owner {
            if !self
                .entry_by_id(id)
                .is_some_and(|entry| entry.owner == caller.owner)
            {
                log::info!("permissions: requester has no such entry");
                return PermissionMutation::Rejected {
                    entry_id: id.to_owned(),
                    error: "unknown permission entry".into(),
                };
            }
        }
        let foreign_revoke = action == "revoke"
            && caller.revoke_scope == RevokeScope::Own
            && self
                .entry_by_id(id)
                .is_some_and(|entry| entry.owner != caller.owner);
        if widening || foreign_revoke {
            return self.file_widen(id, action, &caller.owner, requested);
        }
        let outcome = self.apply_mutation(id, action, None, ApprovalChoice::Once);
        log::info!(
            "permission_monitor: mutate {action} id={id:?} actor={} revoke_scope={:?} outcome={}",
            caller.owner,
            caller.revoke_scope,
            mutation_label(&outcome)
        );
        outcome
    }

    fn file_widen(
        &self,
        id: &str,
        action: &str,
        actor: &RecordOwner,
        requested: Option<ApprovalChoice>,
    ) -> PermissionMutation {
        let Some(entry) = self.entry_by_id(id) else {
            log::info!("permission_monitor: widen {action} missing id={id:?} actor={actor:?}");
            return PermissionMutation::Missing {
                entry_id: id.to_string(),
            };
        };
        if action == "reset" && entry.kind != "deny" {
            return PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error: "reset only clears a stored denial".to_string(),
            };
        }
        if action == "allow" && entry.kind == "allow" {
            return PermissionMutation::Applied {
                entry_id: id.to_string(),
            };
        }
        if action == "allow" && entry.kind == "in use" {
            return PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error: "allow replaces a denial or approves a pending ask".to_string(),
            };
        }
        use super::principal::GrantLifetime;
        let lifetime = entry.owner.grant_lifetime();
        let duration = match requested {
            Some(ApprovalChoice::Always) if lifetime == GrantLifetime::Session => {
                ApprovalChoice::Session
            }
            Some(choice) => choice,
            None if self.pending_exists(id) => ApprovalChoice::Once,
            None if lifetime.standing_duration() == GrantDuration::Session => ApprovalChoice::Session,
            None => ApprovalChoice::Always,
        };
        if action == "allow" {
            if !duration.allowed_for(&entry.owner) {
                return PermissionMutation::Rejected {
                    entry_id: id.to_string(),
                    error: "the requested duration exceeds this caller's grant lifetime"
                        .to_string(),
                };
            }
            if let Some(error) = self.once_for_stored_secret_denial(id, duration) {
                return PermissionMutation::Rejected {
                    entry_id: id.to_string(),
                    error,
                };
            }
        }
        let shown = if action == "allow" {
            format!("{action} ({})", duration.duration_label(&entry.owner))
        } else {
            action.to_string()
        };
        match self.file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::PermissionChange,
            actor: actor.clone(),
            resource: entry.tool.clone(),
            summary: format!(
                "Approve {shown} for {} {} ({id}). A request cannot widen this by itself.",
                entry.actor_id, entry.tool
            ),
            expires_at: None,
            run_tag: Some(format!("{action}:{id}")),
        }) {
            Ok(needs_you_id) => {
                self.widens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        needs_you_id.clone(),
                        PendingWiden {
                            entry_id: id.to_string(),
                            action: action.to_string(),
                            duration,
                        },
                    );
                log::info!(
                    "permission_monitor: widen {action} id={id:?} filed needs_you={needs_you_id} actor={actor:?}"
                );
                PermissionMutation::NeedsYou {
                    needs_you_id,
                    entry_id: id.to_string(),
                }
            }
            Err(error) => PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error,
            },
        }
    }

    fn apply_mutation(
        &self,
        id: &str,
        action: &str,
        evidence: Option<CoveredDecision<'_>>,
        duration: ApprovalChoice,
    ) -> PermissionMutation {
        match (action, evidence) {
            ("revoke", _) => self.revoke_entry(id),
            ("reset", Some(_)) => self.reset_entry(id),
            ("allow", Some(evidence)) => self.allow_entry(id, evidence, duration),
            ("reset" | "allow", None) => PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error: "only the person at the desktop can widen this".to_string(),
            },
            _ => PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error: "action must be reset, allow, or revoke".to_string(),
            },
        }
    }

    fn revoke_entry(&self, id: &str) -> PermissionMutation {
        if self.pending_exists(id) {
            return match self.cancel_pending(id) {
                Ok(()) => PermissionMutation::Applied {
                    entry_id: id.to_string(),
                },
                Err(error) => PermissionMutation::Rejected {
                    entry_id: id.to_string(),
                    error,
                },
            };
        }
        let Some(entry) = self.entry_by_id(id) else {
            return PermissionMutation::Missing {
                entry_id: id.to_string(),
            };
        };
        if entry.kind == "deny" {
            return PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error: "a denial is cleared with reset, not revoke".to_string(),
            };
        }
        self.removal_outcome(id)
    }

    /// Remove a stored entry for `revoke` or `reset`, reporting a removal that
    /// could not be saved as rejected, with what is in effect now.
    fn removal_outcome(&self, id: &str) -> PermissionMutation {
        match self.revoke_grant_id(id) {
            Ok(true) => {
                self.note_retire_due("entry removed");
                PermissionMutation::Applied {
                    entry_id: id.to_string(),
                }
            }
            Ok(false) => PermissionMutation::Missing {
                entry_id: id.to_string(),
            },
            Err(error) => {
                // The entry may be gone even though its removal was not saved.
                self.note_retire_due("entry removal not saved");
                PermissionMutation::Rejected {
                    entry_id: id.to_string(),
                    error,
                }
            }
        }
    }

    fn reset_entry(&self, id: &str) -> PermissionMutation {
        let Some(entry) = self.entry_by_id(id) else {
            return PermissionMutation::Missing {
                entry_id: id.to_string(),
            };
        };
        if entry.kind != "deny" {
            return PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error: "reset only clears a stored denial".to_string(),
            };
        }
        self.removal_outcome(id)
    }

    /// A Once grant on a secret belongs to the call that filed its card, so a
    /// stored denial, which has no such call, cannot become one (stint 1754).
    fn once_for_stored_secret_denial(&self, id: &str, choice: ApprovalChoice) -> Option<String> {
        if choice != ApprovalChoice::Once {
            return None;
        }
        let store = self.store();
        let record = store.records().iter().find(|row| row.grant_id == id)?;
        (record.decision == Decision::Deny
            && record
                .target_type
                .is_live_secret(&record.target_id, &record.trust_origin))
        .then(|| {
            "once is not allowed for a stored secret denial: a one-time allow belongs to the call that asked, and a stored denial has none. Allowed durations: session, always"
                .to_string()
        })
    }

    fn allow_entry(
        &self,
        id: &str,
        evidence: CoveredDecision<'_>,
        choice: ApprovalChoice,
    ) -> PermissionMutation {
        if self.pending_exists(id) {
            let applied = self.approve_pending_inner(id, choice, Some(evidence));
            self.drain_retirements();
            return match applied {
                Ok(()) => PermissionMutation::Applied {
                    entry_id: id.to_string(),
                },
                Err(error) => PermissionMutation::Rejected {
                    entry_id: id.to_string(),
                    error,
                },
            };
        }
        let record = {
            let store = self.store();
            store
                .records()
                .iter()
                .find(|record| record.grant_id == id)
                .cloned()
        };
        let Some(record) = record else {
            return PermissionMutation::Missing {
                entry_id: id.to_string(),
            };
        };
        if record.decision == Decision::Allow {
            return PermissionMutation::Applied {
                entry_id: id.to_string(),
            };
        }
        if record.decision != Decision::Deny {
            return PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error: "allow replaces a denial or approves a pending ask".to_string(),
            };
        }
        if let Some(error) = self.once_for_stored_secret_denial(id, choice) {
            return PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error,
            };
        }
        let grant_id = format!("grant_{}", uuid::Uuid::new_v4());
        let mut allow = record.clone();
        allow.grant_id = grant_id.clone();
        allow.decision = Decision::Allow;
        (allow.duration, allow.source, allow.session_id, allow.expires_at) = match choice {
            ApprovalChoice::Once => (GrantDuration::Once, GrantSource::Session, None, None),
            ApprovalChoice::Session => (
                GrantDuration::Session,
                GrantSource::Session,
                Some(self.session_id.clone()),
                None,
            ),
            _ => (
                GrantDuration::Always,
                GrantSource::User,
                None,
                Some(self.now_secs() + ALWAYS_TTL_SECS),
            ),
        };
        allow.tool_scoped = true;
        allow.consumed = false;
        allow.created_at = self.now_secs();
        let store = self.store();
        if let Err(error) = store.check_record(&allow) {
            return PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error,
            };
        }
        // A plugin capability denial blocks the id for every package, and an
        // allow answers only the package it was given to, which this row does
        // not name: allowing lifts the denial, and the next use asks for the
        // running package (stint 1279 A2b).
        let lift_only =
            record.actor.kind() == ActorType::Plugin && record.target_type == TargetType::Capability;
        let persist = if lift_only {
            Persist::Always
        } else {
            Persist::for_rows(std::slice::from_ref(&allow))
        };
        let ((), saved) = self.commit_held(store, "allow_entry", persist, |rows| {
            if !lift_only {
                insert_row(rows, allow);
            }
            rows.retain(|row| row.grant_id != id);
        });
        if let Err(unsaved) = saved {
            let message = unsaved.message("Allowed");
            log::error!("permission_monitor: {message}");
            return PermissionMutation::Rejected {
                entry_id: id.to_string(),
                error: message,
            };
        }
        let _ = self.audit(&AuditFact {
            kind: "grant".to_string(),
            actor: record.owner(),
            call_id: String::new(),
            grant_id: grant_id.clone(),
            resource_id: record.resource_id.unwrap_or_default(),
            args_fingerprint: String::new(),
            operation_id: String::new(),
            decision: if lift_only { "deny_lifted" } else { "allow_until" }.to_string(),
            revision_before: id.to_string(),
            revision_after: grant_id.clone(),
        });
        // The denial's id is gone now that the swap is saved.
        if lift_only {
            log::info!("permission_monitor: lifted plugin capability denial {id}; next use asks");
            self.note_retire_due("denial lifted");
            return PermissionMutation::Applied {
                entry_id: id.to_string(),
            };
        }
        log::info!("permission_monitor: allowed {id} as {grant_id}");
        self.note_retire_due("denial replaced by allow");
        PermissionMutation::Applied { entry_id: grant_id }
    }

    fn pending_exists(&self, id: &str) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|row| row.id == id)
    }

    fn entry_by_id(&self, id: &str) -> Option<PermissionEntry> {
        self.list_entries().into_iter().find(|entry| entry.id == id)
    }

    fn record_tool_scoped(
        &self,
        binding: &ExactBinding,
        decision: Decision,
        expires_at: Option<i64>,
        evidence: CoveredDecision<'_>,
    ) -> Result<String, String> {
        let grant_id = format!("grant_{}", uuid::Uuid::new_v4());
        let duration = binding.owner().grant_lifetime().standing_duration();
        let mut record =
            GrantRecord::from_binding(binding, decision, duration, GrantSource::User, &grant_id);
        if is_plugin_capability(binding) {
            // Plugin-wide, like a remembered allow (stint 1489).
            record.instance_id = None;
            record.context_id = None;
        }
        record.tool_scoped = true;
        record.expires_at = expires_at;
        record.session_id = (duration == GrantDuration::Session).then(|| self.session_id.clone());
        self.store()
            .save_decisions("record_tool_scoped", vec![record], evidence)
            .inspect_err(|error| {
                log::error!("permission_monitor: {error}");
            })?;
        log::info!(
            "permission_monitor: stored tool-scoped {} {grant_id} tool={}",
            decision.as_str(),
            binding.target_id
        );
        Ok(grant_id)
    }

    fn list_pending(&self) -> Vec<PendingView> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(pending_view)
            .collect()
    }

    /// Pending requests whose stored binding names `workspace`. A projection
    /// for one workspace never shows another's (Codex 3290 r2).
    fn list_pending_in_workspace(&self, workspace: &Path) -> Vec<PendingView> {
        let workspace = crate::platform::path::canonical_or_self(workspace);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|row| {
                crate::platform::path::canonical_or_self(&row.binding.workspace_root) == workspace
            })
            .map(pending_view)
            .collect()
    }

    fn show_pending(&self, id: &str) -> Option<PendingView> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|row| row.id == id)
            .map(pending_view)
    }

    /// A socket, CLI, or synthetic-input resolve. The pending stays, no grant
    /// is written, and the audit records the refusal.
    pub fn refuse_client_resolve(&self, pending_id: &str) {
        self.audit_refusal(&RecordOwner::Host("socket".into()), pending_id);
    }

    fn audit_refusal(&self, requester: &RecordOwner, pending_id: &str) {
        let actor = requester.clone();
        let _ = self.audit(&AuditFact {
            kind: "refuse".to_string(),
            actor,
            call_id: pending_id.to_string(),
            grant_id: String::new(),
            resource_id: String::new(),
            args_fingerprint: String::new(),
            operation_id: String::new(),
            decision: "refused_resolve".to_string(),
            revision_before: String::new(),
            revision_after: String::new(),
        });
        log::info!("permission_monitor: refused resolve pending={pending_id}");
    }

    /// Start one paint. Buttons published earlier belong to the previous frame.
    pub fn begin_sheet_frame(&self) {
        let _ = self.sheet_open_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Record the buttons this frame actually drew.
    pub fn publish_sheet_buttons(&self, buttons: &[(&str, [f64; 4])]) {
        let next: Vec<SheetButton> = buttons
            .iter()
            .map(|(label, bounds)| SheetButton {
                label: (*label).to_string(),
                bounds: *bounds,
            })
            .collect();
        let mut guard = self.sheet_buttons.lock().unwrap_or_else(|e| e.into_inner());
        let labels_changed = guard.len() != next.len()
            || guard
                .iter()
                .zip(next.iter())
                .any(|(old, new)| old.label != new.label);
        if labels_changed {
            log::info!(
                "permission_monitor: sheet buttons published count={}",
                next.len()
            );
        }
        *guard = next;
        self.sheet_published_epoch.store(
            self.sheet_open_epoch.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }

    /// Drop buttons when this frame did not draw the sheet.
    pub fn finish_sheet_frame(&self) {
        if self.sheet_published_epoch.load(Ordering::Relaxed)
            != self.sheet_open_epoch.load(Ordering::Relaxed)
        {
            self.sheet_buttons
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    pub fn sheet_buttons_json(&self) -> Vec<serde_json::Value> {
        self.sheet_buttons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|button| {
                serde_json::json!({
                    "label": button.label,
                    "bounds": button.bounds,
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub fn issue_credential(&self, pane_id: Option<u64>, actor_id: &str) -> String {
        self.insert_credential(actor_id, CredentialBinding::Fixed { pane_id }, None)
    }

    fn insert_credential(
        &self,
        actor_id: &str,
        binding: CredentialBinding,
        ai_ledger_id: Option<&'static str>,
    ) -> String {
        let token = format!("cred_{}", uuid::Uuid::new_v4());
        let pane_id = binding.pane_id();
        self.credentials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                token.clone(),
                SessionCredential {
                    token: token.clone(),
                    actor_id: actor_id.to_string(),
                    binding,
                    ai_ledger_id,
                },
            );
        log::info!(
            "permission_monitor: issued call credential for actor={actor_id} pane={pane_id:?}"
        );
        token
    }

    /// Issue the call credential for a constructed pane from its incarnation
    /// handle, which the credential carries (stint 1632). Only pane
    /// construction calls this.
    pub(crate) fn issue_pane_credential(
        &self,
        binding: &std::sync::Arc<super::pane_authority::LivePaneAuthority>,
    ) -> String {
        self.issue_pane_credential_for(binding, "pi")
    }

    /// The host stamps the AI identity at issue. Only the native Assistant's
    /// RPC launcher may issue a credential with the `assistant` identity.
    pub(crate) fn issue_pane_credential_for(
        &self,
        binding: &std::sync::Arc<super::pane_authority::LivePaneAuthority>,
        ai_ledger_id: &'static str,
    ) -> String {
        self.insert_credential(
            binding.principal().actor_id(),
            CredentialBinding::Pane(binding.clone()),
            Some(ai_ledger_id),
        )
    }

    /// Resolve the host-issued Assistant identity for a live incarnation.
    pub(crate) fn authenticate_pi_proxy(
        &self,
        token: &str,
    ) -> Result<std::sync::Arc<super::pane_authority::LivePaneAuthority>, PiProxyAuthError> {
        use super::pane_authority::Lifecycle;

        // shortcut: Assistant-pane-only, no grant; upgrade to a scoped ai grant through the evaluator with peer-authenticated transport (stint 2113)
        // shortcut: bearer over loopback TCP is not peer-authenticated, so a same-user process holding the token can spend within caps; upgrade to a peer-authenticated Unix-socket transport (follow-up stint)
        let creds = self.credentials.lock().unwrap_or_else(|e| e.into_inner());
        let credential = creds.get(token).ok_or(PiProxyAuthError::Unauthorized)?;
        match &credential.binding {
            CredentialBinding::Pane(live) if live.lifecycle() == Lifecycle::Live => {
                if credential.ai_ledger_id == Some(ASSISTANT_AI_LEDGER_ID) {
                    Ok(live.clone())
                } else {
                    Err(PiProxyAuthError::Forbidden {
                        pane_id: live.pane_id(),
                    })
                }
            }
            _ => Err(PiProxyAuthError::Unauthorized),
        }
    }

    /// The incarnation a live call credential was issued from.
    #[cfg(test)]
    pub(crate) fn credential_authority(
        &self,
        token: &str,
    ) -> Option<std::sync::Arc<super::pane_authority::LivePaneAuthority>> {
        self.credentials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .and_then(|cred| match &cred.binding {
                CredentialBinding::Pane(live) => Some(live.clone()),
                CredentialBinding::Fixed { .. } => None,
            })
    }

    /// What a credential alone resolves to, as the transports that carry
    /// only a credential see it: its incarnation's grant and scope, or
    /// `StaleCredential` once revoked. Tests only; the socket always pairs
    /// a credential with its classified caller (`authenticate_call`).
    #[cfg(test)]
    pub(crate) fn authenticate_credential_for_test(
        &self,
        token: &str,
    ) -> Result<VerifiedCaller, IdentityError> {
        let live = self
            .credential_authority(token)
            .ok_or(IdentityError::StaleCredential)?;
        if live.is_revoked() {
            return Err(IdentityError::StaleCredential);
        }
        let scope = live.scope();
        Ok(VerifiedCaller {
            principal: super::principal::Principal::Pane(live.principal()),
            actor_scope: ActorScope::User,
            pane_id: Some(live.pane_id()),
            context_id: scope.context_id,
            workspace_root: crate::platform::path::canonical_or_self(&scope.workspace_root),
            authority: Some(live),
        })
    }

    /// Revoke a call credential; it authenticates nothing afterwards.
    pub(crate) fn revoke_credential(&self, token: &str) {
        let removed = self
            .credentials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(token);
        if let Some(cred) = removed {
            log::info!(
                "permission_monitor: revoked call credential for actor={} pane={:?}",
                cred.actor_id,
                cred.binding.pane_id()
            );
        }
    }

    /// Socket identity (stint 1285). The caller is what the host classified
    /// from the kernel; a credential, when one is presented, must have been
    /// issued from the very authority handle of the caller's live terminal
    /// incarnation. A credential from another pane, another incarnation, a
    /// revoked pane, or presented by an outside or unidentified caller is
    /// refused. No socket caller is ever the human.
    pub(crate) fn authenticate_call(
        &self,
        caller: &super::caller::SocketCaller,
        credential: Option<&str>,
    ) -> Result<VerifiedCaller, IdentityError> {
        use super::caller::SocketCaller;
        let pane = match caller {
            SocketCaller::Pane(pane) => pane,
            SocketCaller::External(_) | SocketCaller::Unidentified(_) => {
                if credential.is_some() {
                    log::info!(
                        "permission_monitor: call credential presented by a {} caller",
                        caller.class()
                    );
                    return Err(IdentityError::Mismatch);
                }
                return Err(IdentityError::Missing);
            }
        };
        if let Some(token) = credential {
            let creds = self.credentials.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cred) = creds.get(token).filter(|cred| cred.token == token) else {
                log::info!("permission_monitor: stale or unknown call credential");
                return Err(IdentityError::StaleCredential);
            };
            let same_handle = match &cred.binding {
                CredentialBinding::Pane(live) => std::sync::Arc::ptr_eq(live, &pane.authority),
                #[cfg(test)]
                CredentialBinding::Fixed { pane_id, .. } => *pane_id == Some(pane.terminal_pane),
            };
            if !same_handle {
                log::info!(
                    "permission_monitor: credential for {:?} presented by pane {} incarnation {}",
                    cred.binding.pane_id(),
                    pane.terminal_pane,
                    pane.authority.incarnation()
                );
                return Err(IdentityError::Mismatch);
            }
        }
        if pane.authority.is_revoked() {
            log::info!(
                "permission_monitor: revoked pane {} incarnation {}",
                pane.terminal_pane,
                pane.authority.incarnation()
            );
            return Err(IdentityError::StaleCredential);
        }
        let scope = pane.authority.scope();
        log::info!(
            "permission_monitor: authenticated pane={} incarnation={} context={} revision={} credential={}",
            pane.terminal_pane,
            pane.authority.incarnation(),
            scope.context_id,
            scope.revision,
            credential.is_some()
        );
        Ok(VerifiedCaller {
            principal: pane.principal(),
            actor_scope: ActorScope::User,
            pane_id: Some(pane.terminal_pane),
            context_id: scope.context_id,
            workspace_root: crate::platform::path::canonical_or_self(&scope.workspace_root),
            authority: Some(pane.authority.clone()),
        })
    }

    /// A refusal that never starts the tool. The audit row and the info line
    /// are the same fact: callers can read the row, and the host log shows it.
    pub fn note_denial(
        &self,
        actor: &RecordOwner,
        call_id: &str,
        resource: &str,
        operation_id: &str,
        decision: &str,
    ) {
        let _ = self.audit(&AuditFact {
            kind: "deny".to_string(),
            actor: actor.clone(),
            call_id: call_id.to_string(),
            grant_id: String::new(),
            resource_id: resource.to_string(),
            args_fingerprint: String::new(),
            operation_id: operation_id.to_string(),
            decision: decision.to_string(),
            revision_before: String::new(),
            revision_after: String::new(),
        });
        trace_gate(format!(
            "permission_monitor: deny actor={actor} call_id={call_id} decision={decision} resource={resource} op={operation_id}"
        ));
    }

    fn restore_audit_window(&self, history: &str) {
        let mut recent = std::collections::VecDeque::new();
        for line in history.lines().rev().take(AUDIT_MEM_CAP) {
            let envelope: super::seal::AuditEnvelope = match serde_json::from_str(line) {
                Ok(envelope) => envelope,
                Err(_) => {
                    log::warn!("permission_monitor: could not decode verified audit envelope");
                    continue;
                }
            };
            // Serde errors can include values from the sealed record.
            let decode = || -> Result<AuditFact, &'static str> {
                let mut fact: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(&envelope.fact).map_err(|_| "invalid fact object")?;
                let owner = match fact.remove("owner") {
                    Some(owner) => owner,
                    None => {
                        let actor = fact
                            .get("actor")
                            .and_then(serde_json::Value::as_str)
                            .ok_or("missing or invalid legacy actor")?
                            .to_owned();
                        // The seal layer wrote these markers without action metadata.
                        if actor == "host"
                            && matches!(
                                fact.get("kind").and_then(serde_json::Value::as_str),
                                Some("legacy_migration" | "key_rotation")
                            )
                        {
                            for field in [
                                "call_id",
                                "grant_id",
                                "resource_id",
                                "args_fingerprint",
                                "operation_id",
                                "revision_before",
                                "revision_after",
                            ] {
                                fact.entry(field).or_insert_with(|| serde_json::json!(""));
                            }
                        }
                        serde_json::json!(RecordOwner::Legacy(actor))
                    }
                };
                fact.insert("actor".into(), owner);
                serde_json::from_value(fact.into()).map_err(|_| "unknown record shape")
            };
            match decode() {
                Ok(fact) => recent.push_front(fact),
                Err(reason) => log::warn!(
                    "permission_monitor: skipped undecodable sealed audit fact seq={}: {reason}",
                    envelope.seq
                ),
            }
        }
        log::info!("permission_monitor: restored {} audit facts", recent.len());
        *self.audit_mem.lock().unwrap_or_else(|e| e.into_inner()) = recent;
    }

    fn audit_records(&self) -> Vec<AuditFact> {
        self.audit_mem
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Audit a user-initiated vault mutation. This records no permission grant
    /// and accepts metadata only, so secret values cannot enter the audit.
    pub(crate) fn note_secret_mutation(
        &self,
        call_id: &str,
        resource: &str,
        operation: &str,
        outcome: &str,
    ) -> Result<(), String> {
        self.audit(&AuditFact {
            kind: "secret_mutation".into(),
            actor: RecordOwner::Host("user:secrets".into()),
            call_id: call_id.into(),
            resource_id: resource.into(),
            operation_id: operation.into(),
            decision: outcome.into(),
            grant_id: String::new(),
            args_fingerprint: String::new(),
            revision_before: String::new(),
            revision_after: String::new(),
        })
    }

    /// Last audited secret-use timestamps. Legacy rows lack a timestamp and
    /// stay unknown; unverified audit data must never be presented as fact.
    pub(crate) fn secret_last_uses(&self) -> Result<BTreeMap<String, u64>, String> {
        let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        let mut uses = BTreeMap::new();
        let Some(path) = &self.audit_path else {
            return Ok(uses);
        };
        if !path.exists() {
            return Ok(uses);
        }
        super::seal::verify_audit(&self.custody()?, path)?;
        let text = std::fs::read_to_string(path).map_err(|error| {
            log::warn!("secrets_manager: audit metadata read failed: {error}");
            "Could not read secret-use metadata.".to_string()
        })?;
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let envelope: serde_json::Value = serde_json::from_str(line)
                .map_err(|_| "Invalid secret audit envelope.".to_string())?;
            let fact: serde_json::Value =
                serde_json::from_str(envelope["fact"].as_str().unwrap_or(""))
                    .map_err(|_| "Invalid secret audit fact.".to_string())?;
            if fact["kind"] == "outcome"
                && fact["decision"] == "ok"
                && fact["call_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("secret-read-"))
            {
                if let (Some(resource), Some(timestamp)) =
                    (fact["resource_id"].as_str(), fact["timestamp"].as_u64())
                {
                    uses.insert(resource.to_string(), timestamp);
                }
            }
        }
        Ok(uses)
    }

    /// Keep `fact` in the bounded in-memory window, evicting the oldest row.
    fn remember_audit(&self, fact: AuditFact) {
        let mut mem = self.audit_mem.lock().unwrap_or_else(|e| e.into_inner());
        mem.push_back(fact);
        while mem.len() > AUDIT_MEM_CAP {
            mem.pop_front();
        }
    }

    pub(super) fn audit(&self, fact: &AuditFact) -> Result<(), String> {
        let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        self.audit_locked(fact)
    }

    /// `audit` plus extra flight-recorder fields (`context_id`,
    /// `pending_request_id`, desktop `choice`). The extras never reach the
    /// sealed audit row.
    fn audit_with(&self, fact: &AuditFact, extra: serde_json::Value) -> Result<(), String> {
        let _admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        self.audit_locked_with(fact, extra)
    }

    fn audit_locked(&self, fact: &AuditFact) -> Result<(), String> {
        self.audit_locked_with(fact, serde_json::Value::Null)
    }

    /// Mirror an audit fact into the session flight trace as a timestamped
    /// `permission_ask` / `permission_decision` / `permission_use` row,
    /// correlated by `call_id`. Ephemeral monitors have no profile and stay
    /// off disk.
    fn trace_audit(&self, fact: &AuditFact, extra: &serde_json::Value) {
        let Some(profile) = self.profile_dir.as_deref() else {
            return;
        };
        let kind = match fact.kind.as_str() {
            "ask" => "permission_ask",
            "grant" | "deny" => "permission_decision",
            "use" => "permission_use",
            _ => "permission_audit",
        };
        let mut data = serde_json::json!({
            "audit_kind": fact.kind,
            "actor": fact.actor.label(),
            "grant_id": fact.grant_id,
            "resource_id": fact.resource_id,
            "operation_id": fact.operation_id,
            "decision": fact.decision,
        });
        let mut context_id = None;
        if let Some(extra) = extra.as_object() {
            context_id = extra.get("context_id").and_then(|v| v.as_u64());
            for (key, value) in extra {
                if key != "context_id" {
                    data[key] = value.clone();
                }
            }
        }
        let call_id = (!fact.call_id.is_empty()).then_some(fact.call_id.as_str());
        crate::host::flight_recorder::record_in(profile, kind, context_id, None, call_id, data);
    }

    fn audit_locked_with(&self, fact: &AuditFact, extra: serde_json::Value) -> Result<(), String> {
        if self.fail_audit.load(Ordering::SeqCst) {
            log::error!(
                "permission_monitor: audit write failed (injected) kind={}",
                fact.kind
            );
            return Err("audit write failed".to_string());
        }
        if let Some(path) = &self.audit_path {
            // Stamp the persisted event once. AuditFact is also serialized by
            // the live audit API, where serialization time is not event time.
            let mut persisted_fact = serde_json::to_value(fact)
                .map_err(|error| format!("audit serialization failed: {error}"))?;
            persisted_fact["owner"] = serde_json::json!(fact.actor);
            persisted_fact["timestamp"] = serde_json::json!(self.now_secs());
            let appended = match self.custody() {
                Ok(host) => super::seal::append_audit(&host, path, &persisted_fact),
                Err(error) => Err(super::seal::SealError::Io(error)),
            };
            match appended {
                Ok(()) => super::integrity::note_saved_file(path),
                Err(super::seal::SealError::Untrusted(reason)) => {
                    self.raise_integrity(&super::seal::IntegrityFault {
                        file: "permission-audit.jsonl".to_string(),
                        reason,
                    });
                    return Err("audit integrity check failed".to_string());
                }
                Err(super::seal::SealError::Io(reason)) => {
                    log::error!(
                        "permission_monitor: audit write {}: {reason}",
                        path.display()
                    );
                    return Err(reason);
                }
            }
        }
        // After the append: the window never shows a row the sealed log lacks.
        self.remember_audit(fact.clone());
        self.trace_audit(fact, &extra);
        trace_gate(format!(
            "permission_monitor: audit {} actor={} call_id={} grant_id={} resource={} op={}",
            fact.kind, fact.actor, fact.call_id, fact.grant_id, fact.resource_id, fact.operation_id
        ));
        Ok(())
    }
}

/// Whether a declared capability with no stored decision is withheld at
/// launch until a person grants it (otherwise it is auto-granted).
pub(crate) fn declared_capability_needs_click(capability_id: &str) -> bool {
    match crate::app::permissions::Capability::try_from(capability_id) {
        Ok(cap) => cap.is_sensitive(),
        Err(_) => crate::app::permissions::wasm_capability_requires_consent(capability_id),
    }
}

pub(super) fn stored_capability_decision(
    rows: &[GrantRecord],
    plugin_id: &str,
    package: &str,
    workspace: &Path,
    capability_id: &str,
    now: i64,
) -> Option<Decision> {
    let mut allow = false;
    let mut ask = false;
    let mut deny = false;
    for record in rows {
        if record.actor.kind() != ActorType::Plugin
            || record.actor.id() != plugin_id
            || record.target_type != TargetType::Capability
            || record.target_id != capability_id
            || record.workspace_root.as_deref() != Some(workspace)
            || !record.binds_package(package)
        {
            continue;
        }
        if record.expires_at.is_some_and(|expires| now >= expires) {
            continue;
        }
        // An exact allow (once, fingerprint, pane or resource bound) answers
        // only its own requests through `admit`; it never becomes a launch-set
        // capability (stint 1489). An exact denial still withholds.
        if record.binding_schema >= 1 && record.decision != Decision::Deny {
            continue;
        }
        match record.decision {
            Decision::Deny => deny = true,
            Decision::Ask => ask = true,
            Decision::Allow => allow = true,
        }
    }
    if deny {
        Some(Decision::Deny)
    } else if ask {
        Some(Decision::Ask)
    } else if allow {
        Some(Decision::Allow)
    } else {
        None
    }
}

fn snake<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .map(|value| match value {
            serde_json::Value::String(text) => text,
            other => other.to_string(),
        })
        .unwrap_or_default()
}

fn when_label(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|stamp| stamp.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| unix.to_string())
}

fn duration_label(record: &GrantRecord) -> &'static str {
    if record.duration == GrantDuration::Session && record.owner().pane().is_some() {
        "pane"
    } else if record.expires_at.is_some() {
        "until"
    } else {
        match record.duration {
            GrantDuration::Once => "once",
            GrantDuration::Session => "session",
            GrantDuration::Always => "always",
            _ => "scoped",
        }
    }
}

fn entry_from_record(record: &GrantRecord) -> PermissionEntry {
    let kind = record.decision.as_str().to_string();
    let duration = duration_label(record).to_string();
    let when = when_label(record.created_at);
    let workspace = record
        .workspace_root
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let owner = record.owner();
    let summary = format!(
        "{} {kind} {duration} {} since {when}",
        owner.label(),
        record.target_id
    );
    PermissionEntry {
        id: record.grant_id.clone(),
        kind,
        duration,
        actor_type: snake(&record.actor.kind()),
        actor_id: owner.label().into(),
        owner,
        tool: record.target_id.clone(),
        resource_id: record.resource_id.clone(),
        resource_scope: snake(&record.resource_scope),
        package_id: record.package_id.clone(),
        created_at: record.created_at,
        expires_at: record.expires_at,
        when,
        source: snake(&record.source),
        workspace,
        summary,
    }
}

fn entry_from_pending(row: &Pending) -> PermissionEntry {
    let when = when_label(row.created_at);
    let workspace = row.binding.workspace_root.display().to_string();
    let owner = row.binding.owner();
    let summary = format!("{} ask {} since {when}", owner.label(), row.tool);
    PermissionEntry {
        id: row.id.clone(),
        kind: "pending".to_string(),
        duration: "ask".to_string(),
        actor_type: snake(&row.binding.actor.kind()),
        actor_id: owner.label().into(),
        owner,
        tool: row.tool.clone(),
        resource_id: row.binding.resource_id.clone(),
        resource_scope: snake(&row.binding.resource_scope),
        package_id: row.binding.package_id.clone(),
        created_at: row.created_at,
        expires_at: None,
        when,
        source: "pending".to_string(),
        workspace,
        summary,
    }
}

fn split_widen_tag(tag: Option<&str>) -> (String, String) {
    let Some(tag) = tag else {
        return (String::new(), String::new());
    };
    let Some((action, entry_id)) = tag.split_once(':') else {
        return (String::new(), String::new());
    };
    if matches!(action, "reset" | "allow") && !entry_id.is_empty() {
        (entry_id.to_string(), action.to_string())
    } else {
        (String::new(), String::new())
    }
}

fn mutation_label(outcome: &PermissionMutation) -> &'static str {
    match outcome {
        PermissionMutation::Applied { .. } => "applied",
        PermissionMutation::NeedsYou { .. } => "needs_you",
        PermissionMutation::Missing { .. } => "missing",
        PermissionMutation::Rejected { .. } => "rejected",
    }
}

/// Info line for the host log. Tests also retain it so a denial can be asserted.
pub fn trace_gate(line: impl AsRef<str>) {
    let line = line.as_ref();
    log::info!("{line}");
    #[cfg(test)]
    {
        let mut buf = gate_log_buf()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Every admission now traces; keep enough lines that a parallel suite
        // cannot drain a test's line between its emit and its assertion.
        if buf.len() > 20_000 {
            buf.drain(0..10_000);
        }
        buf.push(line.to_string());
    }
}

#[cfg(test)]
fn gate_log_buf() -> &'static std::sync::Mutex<Vec<String>> {
    static BUF: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> = std::sync::OnceLock::new();
    BUF.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// True when an info-level gate line containing `fragment` was emitted.
#[cfg(test)]
pub fn gate_log_contains(fragment: &str) -> bool {
    gate_log_buf()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .any(|line| line.contains(fragment))
}

impl serde::Serialize for AuditFact {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let withheld = self.kind == "outcome" && self.decision == RESULT_WITHHELD;
        let mut row = serializer.serialize_struct("AuditFact", if withheld { 8 } else { 10 })?;
        row.serialize_field("kind", &self.kind)?;
        row.serialize_field("actor", self.actor.label())?;
        row.serialize_field("call_id", &self.call_id)?;
        row.serialize_field("grant_id", &self.grant_id)?;
        row.serialize_field("resource_id", &self.resource_id)?;
        row.serialize_field("args_fingerprint", &self.args_fingerprint)?;
        row.serialize_field("operation_id", &self.operation_id)?;
        row.serialize_field("decision", &self.decision)?;
        if !withheld {
            row.serialize_field("revision_before", &self.revision_before)?;
            row.serialize_field("revision_after", &self.revision_after)?;
        }
        row.end()
    }
}

fn pending_view(row: &Pending) -> PendingView {
    let owner = row.binding.owner();
    PendingView {
        actor_id: owner.label().to_owned(),
        owner,
        pending_request_id: row.id.clone(),
        tool: row.tool.clone(),
        resource_id: row.binding.resource_id.clone(),
        args_fingerprint: row.binding.args_fingerprint.clone(),
        workspace_root: row.binding.workspace_root.clone(),
        ask: row.ask.clone(),
        allow_tool: row.binding.target_type == TargetType::PluginConnector,
        context_id: row.binding.context_id,
        instance_id: row.binding.instance_id,
    }
}

/// A plugin asking for a capability by exact request (stint 1489). Its
/// remembered decisions are plugin-wide and settle sibling asks.
fn is_plugin_capability(binding: &ExactBinding) -> bool {
    binding.actor.kind() == ActorType::Plugin && binding.target_type == TargetType::Capability
}

/// Why the broker refuses `choice` for an ask on `binding`, before any
/// grant is written. The one home of the lifetime rules: [`offered`] reads it.
fn refusal(binding: &ExactBinding, tool: &str, choice: ApprovalChoice) -> Result<(), String> {
    let owner = binding.owner();
    if binding.target_type == TargetType::Secret
        && tool == "secret.exec"
        && !matches!(choice, ApprovalChoice::Once | ApprovalChoice::Deny)
    {
        return Err("A secret environment requires a one-use decision for this invocation.".into());
    }
    if choice == ApprovalChoice::AllowTool && binding.target_type != TargetType::PluginConnector {
        return Err("tool allowance is only available for plugin tools".to_string());
    }
    if binding.actor.kind() == ActorType::External
        && binding.target_type == TargetType::Secret
        && super::command_secret_tool(tool)
        && choice == ApprovalChoice::Session
    {
        return Err("An outside terminal needs a one-use approval for this secret.".into());
    }
    if binding.actor.kind() == ActorType::External
        && tool == <super::permit::ReadDashboard as super::permit::Operation>::NAME
        && matches!(choice, ApprovalChoice::Session | ApprovalChoice::Always)
    {
        return Err("An outside terminal needs a one-use approval to read a dashboard.".into());
    }
    if !choice.allowed_for(&owner) {
        return Err(match owner.grant_lifetime() {
            super::principal::GrantLifetime::Pane => "a pane grant lasts until this pane closes",
            _ => "an outside process can be decided once or for this session",
        }
        .to_string());
    }
    // Plugin code is allowed for one exact copy or folder, or not at all
    // (stint 1398); a once or session load has no meaning for a scan. A
    // folder's use of saved secrets is the same kind of decision.
    if is_standing_place(binding)
        && matches!(
            choice,
            ApprovalChoice::Once | ApprovalChoice::Session | ApprovalChoice::AllowTool
        )
    {
        let what = if binding.target_type == TargetType::Package {
            "loading a plugin"
        } else {
            "a folder's use of saved secrets"
        };
        return Err(format!(
            "{what} is allowed or denied, never once: choose Allow or Deny"
        ));
    }
    Ok(())
}

/// The lifetimes an allow on `binding` may take, narrowest first: each
/// lifetime choice [`refusal`] accepts. `AllowTool` widens arguments, not
/// time, so it is not a lifetime.
pub(super) fn offered(binding: &ExactBinding, tool: &str) -> Vec<super::ask::Lifetime> {
    use super::ask::Lifetime;
    let pane = binding.owner().pane().is_some();
    [
        ApprovalChoice::Once,
        ApprovalChoice::Session,
        ApprovalChoice::Always,
    ]
    .into_iter()
    .filter(|choice| refusal(binding, tool, *choice).is_ok())
    .map(|choice| match choice {
        ApprovalChoice::Session if pane => Lifetime::Pane,
        ApprovalChoice::Session => Lifetime::Session,
        ApprovalChoice::Always if is_standing_place(binding) => Lifetime::Standing,
        ApprovalChoice::Always => Lifetime::Days30,
        _ => Lifetime::Once,
    })
    .collect()
}

/// A decision about a place that stands until revoked: never once, and with
/// no expiry.
fn is_standing_place(binding: &ExactBinding) -> bool {
    binding.target_type == TargetType::Package
        || binding.target_id == super::secret_folder::USE_FOLDER_TOOL
}

fn same_pending(row: &Pending, binding: &ExactBinding) -> bool {
    if binding
        .target_type
        .is_live_secret(&binding.target_id, &binding.trust_origin)
        && row.binding.call_id != binding.call_id
    {
        return false;
    }
    row.binding.actor == binding.actor
        && row.binding.agent_run == binding.agent_run
        && row.binding.actor_scope == binding.actor_scope
        && row.binding.trust_origin == binding.trust_origin
        && row.binding.target_id == binding.target_id
        && row.binding.resource_scope == binding.resource_scope
        && row.binding.resource_id == binding.resource_id
        && row.binding.args_fingerprint == binding.args_fingerprint
        && row.binding.package_id == binding.package_id
        && row.binding.instance_id == binding.instance_id
        && row.binding.context_id == binding.context_id
        && row.binding.workspace_root == binding.workspace_root
}

/// Tool-name prefix of every CLI operation request: `cli.op.read` and
/// `cli.op.mutate`. Read and mutate authority are distinct grants.
pub const CLI_OPERATION_TOOL_PREFIX: &str = "cli.op.";

pub fn operation_id_of(input_json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(input_json)
        .ok()
        .and_then(|value| {
            value
                .get("operation_id")
                .and_then(|item| item.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

pub(crate) fn revisions_from_output(output: Option<&str>) -> (String, String) {
    let Some(raw) = output else {
        return (String::new(), String::new());
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (String::new(), String::new());
    };
    let pick = |key: &str| {
        value
            .get(key)
            .map(|item| match item {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default()
    };
    (pick("revision_before"), pick("revision_after"))
}

pub(crate) fn resource_of(tool: &str, input_json: &str) -> (ResourceScope, Option<String>) {
    let parsed = serde_json::from_str::<serde_json::Value>(input_json).ok();
    if tool == ASSISTANT_CROSS_CONTEXT_TOOL {
        let scope = if parsed.as_ref().is_some_and(|args| args["pane"].is_u64()) {
            ResourceScope::Pane
        } else {
            ResourceScope::Workspace
        };
        let id = parsed.as_ref().and_then(|args| args["resource"].as_str()).map(str::to_owned);
        return (scope, id);
    }
    if tool.starts_with(CLI_OPERATION_TOOL_PREFIX) {
        // The caller derives `binding` from verified package, workspace,
        // definition and executable identity. A missing one yields no resource,
        // which no operation grant can match.
        let binding = parsed
            .as_ref()
            .and_then(|value| value.get("binding"))
            .and_then(|item| item.as_str())
            .map(str::to_string);
        return (ResourceScope::PackageIdentity, binding);
    }
    if tool == crate::app::permissions::Capability::NetHttp.as_str() {
        // The approved host list (stint 1489); a different list is a
        // different resource and asks again.
        let scope = parsed
            .as_ref()
            .and_then(|value| value.get("host_scope"))
            .and_then(|item| item.as_str())
            .map(str::to_string);
        return (ResourceScope::Workspace, scope);
    }
    if tool == super::secret_folder::USE_FOLDER_TOOL {
        let id = parsed
            .as_ref()
            .and_then(|value| value.get("workspace_id"))
            .and_then(|item| item.as_str())
            .map(str::to_string);
        return (ResourceScope::Path, id);
    }
    if tool == "secret.exec" {
        let resource = parsed.as_ref().and_then(|input| {
            let scope = input["scope"].as_str()?;
            Some(format!("exec@{scope}#{}", bundle_digest(input_json).ok()?))
        });
        return (ResourceScope::Path, resource);
    }
    if let Some(account) = parsed
        .as_ref()
        .filter(|_| super::command_secret_tool(tool))
        .and_then(|value| value["account"].as_str())
    {
        return (ResourceScope::Path, Some(account.to_string()));
    }
    let place_key = match tool {
        tool if super::command_secret_tool(tool) => Some("scope"),
        _ => None,
    };
    if let Some(place_key) = place_key {
        let name = parsed
            .as_ref()
            .and_then(|value| value.get("name"))
            .and_then(|item| item.as_str());
        let place = parsed
            .as_ref()
            .and_then(|value| value.get(place_key))
            .and_then(|item| item.as_str());
        if let (Some(name), Some(place)) = (name, place) {
            return (ResourceScope::Path, Some(format!("{name}@{place}")));
        }
    }
    let game = parsed.as_ref().and_then(|value| {
        value
            .get("game_id")
            .and_then(|item| item.as_str())
            .map(str::to_string)
    });
    if tool.contains("chess") {
        if let Some(game_id) = game {
            return (ResourceScope::Game, Some(game_id));
        }
    }
    if let Some(doc_id) = parsed.as_ref().and_then(|value| {
        for key in ["clip_id", "resource_id", "document_id"] {
            if let Some(id) = value
                .get(key)
                .and_then(|item| item.as_str())
                .filter(|s| !s.is_empty())
            {
                return Some(id.to_string());
            }
        }
        None
    }) {
        return (ResourceScope::Document, Some(doc_id));
    }
    if let Some(path) = parsed.as_ref().and_then(|value| {
        value
            .get("path")
            .and_then(|item| item.as_str())
            .map(str::to_string)
    }) {
        return (ResourceScope::Path, Some(path));
    }
    (ResourceScope::Workspace, None)
}

/// Canonical argument fingerprint. Duplicate object keys are rejected. Object
/// key order is normalized. String contents and numeric lexemes are preserved.
/// Fingerprint of one event-stream target id. Grants and evaluations share it.
pub fn stream_fingerprint(target_id: &str) -> String {
    let raw = format!(
        "{{\"stream\":{}}}",
        serde_json::to_string(target_id).unwrap_or_else(|_| "\"\"".to_string())
    );
    fingerprint_args(&raw).unwrap_or_default()
}

#[cfg(test)]
#[test]
fn bundle_resource_binds_names_command_and_snapshot() {
    let input =
        serde_json::json!({"scope":"/root","names":["A","B"],"command":"build","definition":"d"});
    let resource = |v: &serde_json::Value| resource_of("secret.exec", &v.to_string()).1.unwrap();
    let first = resource(&input);
    assert!(first.starts_with("exec@/root#"));
    assert_eq!(first.split('#').last().unwrap().len(), 64);
    for (key, value) in [
        ("names", serde_json::json!(["A"])),
        ("definition", "updated".into()),
        ("command", "other".into()),
    ] {
        let mut changed = input.clone();
        changed[key] = value;
        assert_ne!(first, resource(&changed));
    }
}

pub(crate) fn bundle_digest(input: &str) -> Result<String, String> {
    let canonical = canon_string(&parse_canon(input)?);
    Ok(format!("{:x}", Sha256::digest(canonical.as_bytes())))
}

pub fn fingerprint_args(raw: &str) -> Result<String, String> {
    let value = parse_canon(raw)?;
    let canonical = canon_string(&value);
    let mut hasher = Sha256::new();
    hasher.update(b"plexi-args-v1\n");
    hasher.update(canonical.as_bytes());
    Ok(hex_encode(&hasher.finalize()))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

#[derive(Debug)]
enum Canon {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Canon>),
    Object(BTreeMap<String, Canon>),
}

fn canon_string(value: &Canon) -> String {
    match value {
        Canon::Null => "null".to_string(),
        Canon::Bool(flag) => flag.to_string(),
        Canon::Number(lexeme) => lexeme.clone(),
        Canon::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string()),
        Canon::Array(items) => {
            let body = items.iter().map(canon_string).collect::<Vec<_>>().join(",");
            format!("[{body}]")
        }
        Canon::Object(map) => {
            let body = map
                .iter()
                .map(|(key, item)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canon_string(item)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{body}}}")
        }
    }
}

struct Parser<'a> {
    raw: &'a [u8],
    index: usize,
}

fn parse_canon(raw: &str) -> Result<Canon, String> {
    let mut parser = Parser {
        raw: raw.as_bytes(),
        index: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.index != parser.raw.len() {
        return Err("trailing data in tool arguments".to_string());
    }
    Ok(value)
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while let Some(byte) = self.raw.get(self.index) {
            if byte.is_ascii_whitespace() {
                self.index += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self) -> Result<Canon, String> {
        self.skip_ws();
        match self.raw.get(self.index).copied() {
            Some(b'n') => self.consume_lit(b"null", Canon::Null),
            Some(b't') => self.consume_lit(b"true", Canon::Bool(true)),
            Some(b'f') => self.consume_lit(b"false", Canon::Bool(false)),
            Some(b'"') => Ok(Canon::String(self.parse_string()?)),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-') | Some(b'0'..=b'9') => self.parse_number(),
            _ => Err("invalid JSON value".to_string()),
        }
    }

    fn consume_lit(&mut self, lit: &[u8], value: Canon) -> Result<Canon, String> {
        if self.raw[self.index..].starts_with(lit) {
            self.index += lit.len();
            Ok(value)
        } else {
            Err("invalid JSON literal".to_string())
        }
    }

    fn parse_array(&mut self) -> Result<Canon, String> {
        self.index += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.raw.get(self.index) == Some(&b']') {
            self.index += 1;
            return Ok(Canon::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.raw.get(self.index).copied() {
                Some(b',') => {
                    self.index += 1;
                }
                Some(b']') => {
                    self.index += 1;
                    break;
                }
                _ => return Err("invalid JSON array".to_string()),
            }
        }
        Ok(Canon::Array(items))
    }

    fn parse_object(&mut self) -> Result<Canon, String> {
        self.index += 1;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.raw.get(self.index) == Some(&b'}') {
            self.index += 1;
            return Ok(Canon::Object(map));
        }
        loop {
            self.skip_ws();
            if self.raw.get(self.index) != Some(&b'"') {
                return Err("object key must be a string".to_string());
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.raw.get(self.index) != Some(&b':') {
                return Err("expected ':' after object key".to_string());
            }
            self.index += 1;
            let value = self.parse_value()?;
            if map.insert(key.clone(), value).is_some() {
                return Err(format!("duplicate object key {key}"));
            }
            self.skip_ws();
            match self.raw.get(self.index).copied() {
                Some(b',') => self.index += 1,
                Some(b'}') => {
                    self.index += 1;
                    break;
                }
                _ => return Err("invalid JSON object".to_string()),
            }
        }
        Ok(Canon::Object(map))
    }

    fn parse_number(&mut self) -> Result<Canon, String> {
        let start = self.index;
        if self.raw.get(self.index) == Some(&b'-') {
            self.index += 1;
        }
        if self.raw.get(self.index) == Some(&b'0') {
            self.index += 1;
        } else if self.raw.get(self.index).is_some_and(|b| b.is_ascii_digit()) {
            while self.raw.get(self.index).is_some_and(|b| b.is_ascii_digit()) {
                self.index += 1;
            }
        } else {
            return Err("invalid number".to_string());
        }
        if self.raw.get(self.index) == Some(&b'.') {
            self.index += 1;
            if !self.raw.get(self.index).is_some_and(|b| b.is_ascii_digit()) {
                return Err("invalid number".to_string());
            }
            while self.raw.get(self.index).is_some_and(|b| b.is_ascii_digit()) {
                self.index += 1;
            }
        }
        if matches!(self.raw.get(self.index), Some(b'e' | b'E')) {
            self.index += 1;
            if matches!(self.raw.get(self.index), Some(b'+' | b'-')) {
                self.index += 1;
            }
            if !self.raw.get(self.index).is_some_and(|b| b.is_ascii_digit()) {
                return Err("invalid number".to_string());
            }
            while self.raw.get(self.index).is_some_and(|b| b.is_ascii_digit()) {
                self.index += 1;
            }
        }
        let lexeme = std::str::from_utf8(&self.raw[start..self.index])
            .map_err(|_| "invalid number".to_string())?
            .to_string();
        Ok(Canon::Number(lexeme))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.index += 1;
        let mut out = String::new();
        while let Some(byte) = self.raw.get(self.index).copied() {
            self.index += 1;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.raw.get(self.index).copied().ok_or("bad escape")?;
                    self.index += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self
                                .raw
                                .get(self.index..self.index + 4)
                                .ok_or("bad unicode")?;
                            self.index += 4;
                            let text = std::str::from_utf8(hex).map_err(|_| "bad unicode")?;
                            let code = u32::from_str_radix(text, 16).map_err(|_| "bad unicode")?;
                            out.push(char::from_u32(code).ok_or("bad unicode")?);
                        }
                        _ => return Err("bad escape".to_string()),
                    }
                }
                _ => out.push(byte as char),
            }
        }
        Err("unterminated string".to_string())
    }
}

/// Structured error body carried on the Rust result, the JSON bridge, MCP, and CLI.
pub fn structured_error(code: &str, call_id: &str, pending_request_id: Option<&str>) -> String {
    let state = match code {
        "permission_required" => "needs-grant",
        "permission_denied" => "denied",
        "stale_revision" => "stale",
        "edit_conflict" => "conflict",
        "operation_conflict" => "conflict",
        "outcome_unknown" => "unknown",
        _ => "error",
    };
    let retry = if code == "permission_required" {
        "resume_exact_request"
    } else {
        "none"
    };
    let mut error = serde_json::json!({
        "code": code,
        "state": state,
        "pending_request_id": pending_request_id,
        "retry": retry,
    });
    if code == "permission_denied" {
        error["undo"] = serde_json::json!(crate::cli::introspect::permission_undo_text());
    }
    serde_json::json!({
        "schema_version": SCHEMA,
        "call_id": call_id,
        "error": error,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    const TEST_HOST: &crate::broker::custody::HostProcess =
        &crate::broker::custody::HostProcess::for_test();
    use std::time::Duration;

    #[test]
    fn discovery_leaves_once_pending_audit_and_files_unchanged() {
        let profile = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
        let args = r#"{"game_id":"game-1"}"#;
        let once = binding(&fingerprint_args(args).unwrap());
        let ask = ExactBinding {
            target_id: "chess.other".into(),
            ..once.clone()
        };
        let now = monitor.now_secs();
        let expiry = now + 3_600;
        let mut row = GrantRecord::from_binding(
            &once,
            Decision::Allow,
            GrantDuration::Once,
            GrantSource::Session,
            "discovery-once",
        );
        row.expires_at = Some(expiry);
        let blocked = ExactBinding {
            target_id: "chess.blocked".into(),
            ..once.clone()
        };
        let deny = GrantRecord::from_binding(
            &blocked,
            Decision::Deny,
            GrantDuration::Always,
            GrantSource::Managed,
            "discovery-deny",
        );
        monitor.seed_grants_for_test([row, deny], TestGrantSeed::Seal);
        let pending = pending_of(admit_of(&monitor, &ask, args));
        let paths = [
            profile.path().join("grants.toml"),
            profile.path().join("permission-audit.jsonl"),
            queue_path(profile.path()),
        ];
        let files_before = paths.each_ref().map(|path| std::fs::read(path).unwrap());
        let once_request = PermissionRequest::exact(&once);
        let ask_request = PermissionRequest::exact(&ask);
        let blocked_request = PermissionRequest::exact(&blocked);
        let inspect = |request: &PermissionRequest| monitor.inspect(request.clone(), None);
        let audit_before = monitor.audit_mem.lock().unwrap().len();
        for _ in 0..2 {
            assert_eq!(
                inspect(&once_request),
                PermissionInspection {
                    decision: Decision::Allow,
                    reason: InspectionReason::StoredDecision,
                    expires_at: Some(expiry),
                }
            );
            assert_eq!(inspect(&ask_request).decision, Decision::Ask);
            assert_eq!(inspect(&ask_request).reason, InspectionReason::NoCoverage);
            assert_eq!(inspect(&blocked_request).decision, Decision::Deny);
            assert_eq!(
                inspect(&blocked_request).reason,
                InspectionReason::ManagedDecision
            );
        }
        monitor.set_now_for_test(expiry);
        assert_eq!(
            inspect(&once_request).decision,
            Decision::Ask,
            "discovery uses broker time"
        );
        let store = monitor.store();
        let row = store
            .records()
            .iter()
            .find(|row| row.grant_id == "discovery-once")
            .unwrap();
        assert!(!row.consumed);
        assert!(row.bound_operation_id.is_none());
        drop(store);
        let pending_requests = monitor.pending.lock().unwrap();
        assert_eq!(pending_requests.len(), 1);
        assert_eq!(pending_requests[0].id, pending);
        drop(pending_requests);
        let queue = monitor.needs_you.lock().unwrap();
        assert_eq!(queue.len(), 1);
        assert!(queue.contains_key(&pending));
        assert_eq!(monitor.audit_mem.lock().unwrap().len(), audit_before);
        assert_eq!(
            paths.each_ref().map(|path| std::fs::read(path).unwrap()),
            files_before,
        );
        drop(queue);

        monitor.set_now_for_test(now);
        assert!(monitor
            .admit_questions(vec![once_request.clone()], None)
            .is_ok());
        assert_eq!(inspect(&once_request).decision, Decision::Ask);
    }

    #[test]
    fn a_secret_click_reserves_one_claim_for_the_call_that_filed_it() {
        let monitor = PermissionMonitor::ephemeral();
        let principal = crate::broker::principal::Principal::Pane(
            crate::broker::principal::PanePrincipal::for_test(7),
        );
        let req = AdmitRequest {
            call_id: "first",
            tool: "secret.get",
            input_json: r#"{"name":"KEY","scope":"global"}"#,
            principal: &principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: Path::new("/ws"),
            context_id: 0,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::Secret,
        };
        let UseDecision::Required { pending_request_id } = monitor.admit_for_use(req, None) else {
            panic!("expected a card");
        };
        let second = AdmitRequest {
            call_id: "second",
            ..req
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Once)
            .unwrap();
        let UseDecision::Required {
            pending_request_id: other_id,
        } = monitor.admit_for_use(second, None)
        else {
            panic!("the second invocation spent the first click");
        };
        assert_ne!(other_id, pending_request_id);
        monitor
            .approve_pending(&other_id, ApprovalChoice::Once)
            .unwrap();
        monitor.withdraw_live_ask(&other_id).unwrap();
        assert_eq!(monitor.store().records().len(), 1);
        let UseDecision::Allowed { approved, .. } =
            monitor.admit_for_use_if(req, None, Some(&|| true))
        else {
            panic!("first use must claim Once");
        };
        assert!(matches!(
            monitor.admit_for_use_if(req, None, Some(&|| true)),
            UseDecision::Denied
        ));
        assert!(monitor.commit(&approved).is_ok());
        assert!(monitor.open_needs_you().is_empty());

        // A sibling card can also acquire a standing grant before this call claims its Once.
        let ask = |call_id| match monitor.admit(AdmitRequest { call_id, ..req }) {
            Admission::Required { pending_request_id } => pending_request_id,
            _ => panic!("expected a new card"),
        };
        let one = ask("one");
        let session = ask("session");
        monitor
            .approve_pending(&session, ApprovalChoice::Session)
            .unwrap();
        monitor.approve_pending(&one, ApprovalChoice::Once).unwrap();
        let UseDecision::Allowed { grant_id, .. } = monitor.admit_for_use_if(
            AdmitRequest {
                call_id: "one",
                ..req
            },
            None,
            Some(&|| true),
        ) else {
            panic!("the original invocation must finish");
        };
        assert!(monitor
            .store()
            .records()
            .iter()
            .any(|row| row.grant_id == grant_id && row.consumed));
        assert!(matches!(
            monitor.admit(AdmitRequest {
                call_id: "next",
                ..req
            }),
            Admission::Proceed { .. }
        ));
    }

    /// A Once secret grant is spent by the call that filed its card, which a
    /// stored denial lacks: refuse `once` before removing anything (stint 1754).
    #[test]
    fn allowing_a_stored_secret_denial_once_is_refused_and_keeps_the_denial() {
        let monitor = PermissionMonitor::ephemeral();
        let principal = crate::broker::principal::Principal::agent("agent:secret-reader").unwrap();
        let req = AdmitRequest {
            call_id: "first",
            tool: "secret.get",
            input_json: r#"{"name":"KEY","scope":"global"}"#,
            principal: &principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: Path::new("/ws"),
            context_id: 0,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::Secret,
        };
        let UseDecision::Required { pending_request_id } = monitor.admit_for_use(req, None) else {
            panic!("expected a card");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::DenyAlways)
            .unwrap();
        let deny = monitor
            .list_entries()
            .into_iter()
            .find(|entry| entry.kind == "deny")
            .expect("stored denial")
            .id;
        for outcome in [
            monitor.mutate_entry_for(&deny, "allow", &agent_caller(), Some(ApprovalChoice::Once)),
            monitor.apply_mutation(
                &deny,
                "allow",
                DecisionEvidence::for_test(&deny, "allow").admit(&deny, "allow").ok(),
                ApprovalChoice::Once,
            ),
        ] {
            let PermissionMutation::Rejected { error, .. } = outcome else {
                panic!("once must be refused: {outcome:?}");
            };
            assert!(error.contains("session, always"), "{error}");
        }
        assert!(open_permission_changes(&monitor).is_empty());
        assert!(monitor.list_entries().iter().any(|entry| entry.id == deny));
        let PermissionMutation::NeedsYou { needs_you_id, .. } = monitor.mutate_entry_for(
            &deny,
            "allow",
            &agent_caller(),
            Some(ApprovalChoice::Session),
        ) else {
            panic!("session files a widen item");
        };
        monitor.resolve_needs_you_for_test(&needs_you_id, true).unwrap();
        assert!(monitor
            .store()
            .records()
            .iter()
            .any(|r| r.decision == Decision::Allow && r.duration == GrantDuration::Session));
    }

    #[test]
    fn only_the_desktop_approves_and_seal_items_need_the_desktop_to_deny() {
        use NeedsYouKind as K;
        let all = [
            K::ApprovalClick,
            K::Question,
            K::BlockedRun,
            K::PermissionChange,
            K::Integrity,
            K::Keychain,
        ];
        for kind in all {
            assert!(
                kind.surface_may_resolve(ResolveSurface::Desktop, true),
                "{kind:?}"
            );
            assert!(
                kind.surface_may_resolve(ResolveSurface::Desktop, false),
                "{kind:?}"
            );
            for surface in [ResolveSurface::Socket] {
                assert!(
                    !kind.surface_may_resolve(surface, true),
                    "{surface:?} must never approve {kind:?}"
                );
                let seal = matches!(kind, K::Integrity | K::Keychain);
                assert_eq!(
                    kind.surface_may_resolve(surface, false),
                    !seal,
                    "{surface:?} deny of {kind:?}"
                );
            }
        }
    }

    #[test]
    fn non_desktop_resolve_is_refused_and_leaves_the_item_open() {
        let monitor = PermissionMonitor::ephemeral();
        let file = |kind| {
            monitor
                .file_needs_you(NeedsYouFile {
                    kind,
                    actor: RecordOwner::stored(ActorType::Agent, "agent:probe"),
                    resource: "pane:1".to_string(),
                    summary: "probe".to_string(),
                    expires_at: None,
                    run_tag: None,
                })
                .unwrap()
        };
        let question = file(NeedsYouKind::Question);
        let integrity = file(NeedsYouKind::Integrity);
        for surface in [ResolveSurface::Socket] {
            assert_eq!(
                monitor.resolve_needs_you_from(&question, true, surface),
                Err(NeedsYouResolveError::Refused)
            );
            assert_eq!(
                monitor.resolve_needs_you_from(&integrity, false, surface),
                Err(NeedsYouResolveError::Refused)
            );
            assert_eq!(
                monitor.resolve_needs_you_from("ny_unknown", true, surface),
                Err(NeedsYouResolveError::Refused)
            );
        }
        assert_eq!(
            monitor.open_needs_you().len(),
            2,
            "refusals leave items open"
        );
        let denied = monitor
            .resolve_needs_you_from(&question, false, ResolveSurface::Socket)
            .expect("a terminal may still deny a question");
        assert_eq!(denied.resolution, NeedsYouResolution::Denied);
        let acked = monitor
            .resolve_needs_you_from(&integrity, true, ResolveSurface::Desktop)
            .expect("the desktop settles an integrity alert");
        assert_eq!(acked.resolution, NeedsYouResolution::Approved);
        assert!(monitor.open_needs_you().is_empty());
    }

    fn binding(fingerprint: &str) -> ExactBinding {
        ExactBinding {
            agent_run: None,
            actor: crate::broker::principal::Principal::agent("agent:chess")
                .unwrap()
                .into(),
            actor_scope: ActorScope::User,
            trust_origin: "host".to_string(),
            workspace_root: PathBuf::from("/ws"),
            target_type: TargetType::PluginConnector,
            target_id: "chess.play".to_string(),
            resource_scope: ResourceScope::Game,
            resource_id: Some("game-1".to_string()),
            args_fingerprint: fingerprint.to_string(),
            session_id: Some("sess-a".to_string()),
            package_id: "chess".to_string(),
            instance_id: Some(4),
            context_id: Some(9),
            call_id: "call-a".to_string(),
            operation_id: "op-1".to_string(),
        }
    }

    fn admit_of(monitor: &PermissionMonitor, binding: &ExactBinding, args: &str) -> Admission {
        monitor.admit(request_of(binding, args))
    }

    fn request_of<'a>(binding: &'a ExactBinding, args: &'a str) -> AdmitRequest<'a> {
        AdmitRequest {
            call_id: &binding.call_id,
            tool: &binding.target_id,
            input_json: args,
            principal: binding.actor.principal().unwrap(),
            actor_scope: binding.actor_scope,
            trust_origin: &binding.trust_origin,
            workspace_root: &binding.workspace_root,
            context_id: binding.context_id.unwrap_or(0),
            package_id: &binding.package_id,
            instance_id: binding.instance_id.unwrap_or(0),
            target_type: binding.target_type,
        }
    }

    fn agent_caller() -> PermissionCaller {
        PermissionCaller {
            revoke_scope: crate::broker::gate::RevokeScope::Own,
            owner: crate::broker::principal::RecordOwner::stored(
                crate::broker::ActorType::Agent,
                "agent:test",
            ),
        }
    }

    fn human_caller() -> PermissionCaller {
        PermissionCaller {
            revoke_scope: crate::broker::gate::RevokeScope::Any,
            owner: crate::broker::principal::RecordOwner::Host("human".into()),
        }
    }

    fn open_permission_changes(monitor: &PermissionMonitor) -> Vec<NeedsYouRecord> {
        monitor
            .host_records()
            .questions(true)
            .into_iter()
            .filter(|row| row.kind == NeedsYouKind::PermissionChange)
            .collect()
    }

    /// A person can decide a request the moment it is listed. The `ask` row
    /// must already be in the audit chain by then, so the chain never shows a
    /// decision before the question (stint 1758).
    #[test]
    fn a_decision_never_precedes_its_ask_in_the_audit_chain() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let rounds = 30;
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let decider = scope.spawn(|| {
                let mut decided = 0;
                while decided < rounds {
                    if let Some(row) = monitor.list_pending().first() {
                        if monitor
                            .approve_pending(&row.pending_request_id, ApprovalChoice::Once)
                            .is_ok()
                        {
                            decided += 1;
                        }
                    }
                    if done.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                }
            });
            for round in 0..rounds {
                let args = format!(r#"{{"game_id":"game-{round}"}}"#);
                let Admission::Required { .. } = admit_of(&monitor, &binding("ignored"), &args)
                else {
                    panic!("round {round} asks");
                };
                while !monitor.list_pending().is_empty() {
                    std::thread::yield_now();
                }
            }
            done.store(true, std::sync::atomic::Ordering::Release);
            decider.join().unwrap();
        });
        let log = std::fs::read_to_string(dir.path().join("permission-audit.jsonl")).unwrap();
        let kinds: Vec<String> = log
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|env| serde_json::from_str::<serde_json::Value>(env["fact"].as_str()?).ok())
            .filter_map(|fact| fact["kind"].as_str().map(str::to_owned))
            .filter(|kind| matches!(kind.as_str(), "ask" | "grant" | "deny"))
            .collect();
        assert_eq!(kinds.len(), rounds * 2, "{kinds:?}");
        for pair in kinds.chunks(2) {
            assert_eq!(pair[0], "ask", "decision before its ask: {kinds:?}");
        }
    }

    /// File an agent's "allow" widen for a fresh pending ask. Returns the
    /// pending ask id and the widen item id.
    fn widen_for_pending_ask(monitor: &PermissionMonitor) -> (String, String) {
        let Admission::Required { pending_request_id } =
            admit_of(monitor, &binding("ignored"), r#"{"game_id":"game-1"}"#)
        else {
            panic!("first call asks");
        };
        let PermissionMutation::NeedsYou { needs_you_id, .. } =
            monitor.mutate_entry(&pending_request_id, "allow", &agent_caller())
        else {
            panic!("an agent's allow files a widen item");
        };
        assert_eq!(open_permission_changes(monitor).len(), 1, "precondition");
        (pending_request_id, needs_you_id)
    }

    /// Stint 1383: revoking the ask retires the widen item that names it, and
    /// it stays retired across a restart. `list_needs_you` only reads, so the
    /// first assertion fails if the revoke path's own hook is removed.
    #[test]
    fn revoking_an_ask_retires_its_permission_change_through_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let (ask, widen) = widen_for_pending_ask(&monitor);
        let revoked = monitor.mutate_entry(&ask, "revoke", &human_caller());
        assert!(
            matches!(revoked, PermissionMutation::Applied { .. }),
            "{revoked:?}"
        );
        let open: Vec<_> = monitor
            .open_needs_you()
            .into_iter()
            .filter(|row| row.kind == NeedsYouKind::PermissionChange)
            .collect();
        assert!(
            open.is_empty(),
            "the ask is gone, so is its widen item: {open:?}"
        );
        let row = monitor
            .host_records()
            .question(&widen)
            .expect("item record");
        assert_eq!(row.resolution, Some(NeedsYouResolution::Retired));
        let audit = monitor
            .audit_records()
            .into_iter()
            .find(|fact| fact.kind == "needs_you" && fact.operation_id == widen)
            .expect("retirement audited");
        assert_eq!(audit.actor.label(), "host");
        assert!(audit.decision.starts_with("retired:"), "{}", audit.decision);
        drop(monitor);
        let restored = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(open_permission_changes(&restored).is_empty());
    }

    /// Approving a widen item whose ask went away while retirement could not
    /// run (the stores were untrusted, as after an integrity fault) is
    /// recorded retired, never approved. The entry count is the same before
    /// and after on the old code too; the resolution and outcome are the test.
    #[test]
    fn approving_a_permission_change_for_a_gone_ask_is_a_no_op() {
        let monitor = PermissionMonitor::ephemeral();
        let (ask, widen) = widen_for_pending_ask(&monitor);
        monitor.retire_trusted.store(false, Ordering::SeqCst);
        let revoked = monitor.mutate_entry(&ask, "revoke", &human_caller());
        assert!(matches!(revoked, PermissionMutation::Applied { .. }));
        assert_eq!(
            open_permission_changes(&monitor).len(),
            1,
            "untrusted stores retire nothing"
        );
        monitor.retire_trusted.store(true, Ordering::SeqCst);
        let before = monitor.list_entries().len();
        let receipt = monitor
            .resolve_needs_you_from(&widen, true, ResolveSurface::Desktop)
            .expect("the item closes");
        assert_eq!(monitor.list_entries().len(), before);
        assert_eq!(receipt.resolution, NeedsYouResolution::Retired);
        assert_eq!(receipt.run_outcome, RunOutcome::AskGone);
    }

    /// Approving a change that fails to apply never records it approved: the
    /// item stays open with the error.
    #[test]
    fn a_permission_change_that_fails_to_apply_stays_open() {
        let monitor = PermissionMonitor::ephemeral();
        let Admission::Required { pending_request_id } =
            admit_of(&monitor, &binding("ignored"), r#"{"game_id":"game-1"}"#)
        else {
            panic!("first call asks");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Always)
            .unwrap();
        let grant = monitor
            .list_entries()
            .into_iter()
            .find(|entry| entry.kind == "allow")
            .expect("grant")
            .id;
        // "reset" only clears a denial, so applying it to an allow fails.
        let id = monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::PermissionChange,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:test").unwrap(),
                ),
                resource: "chess.play".to_string(),
                summary: "reset an allow".to_string(),
                expires_at: None,
                run_tag: Some(format!("reset:{grant}")),
            })
            .unwrap();
        let result = monitor.resolve_needs_you_from(&id, true, ResolveSurface::Desktop);
        assert!(result.is_err(), "{result:?}");
        assert_eq!(
            monitor.host_records().question(&id).unwrap().resolution,
            None
        );
    }

    /// Stint 1624: load retires every widen item from disk, stale or live;
    /// approving one changes authority, so none crosses a restart.
    #[test]
    fn every_permission_change_from_disk_is_retired_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let (_, live) = widen_for_pending_ask(&monitor);
        let stale = monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::PermissionChange,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:test").unwrap(),
                ),
                resource: "chess.play".to_string(),
                summary: "Approve allow for an entry an older build revoked".to_string(),
                expires_at: None,
                run_tag: Some("allow:grant_gone".to_string()),
            })
            .unwrap();
        drop(monitor);
        let restored = PermissionMonitor::open_profile(dir.path()).unwrap();
        let open: Vec<String> = restored
            .open_needs_you()
            .into_iter()
            .filter(|row| row.kind == NeedsYouKind::PermissionChange)
            .map(|row| row.id)
            .collect();
        assert!(open.is_empty(), "{open:?}");
        for id in [&live, &stale] {
            assert_eq!(
                restored
                    .host_records()
                    .question(id)
                    .and_then(|row| row.resolution),
                Some(NeedsYouResolution::Retired)
            );
        }
    }

    /// The queue is restored before the grant store is (the Keychain reload
    /// path): the stale sweep must not run against the not-yet-loaded store.
    /// The restored widen item is retired by the restart rule (stint 1624),
    /// not by the sweep.
    #[test]
    fn restoring_the_queue_against_an_empty_grant_store_retires_only_as_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let Admission::Required { pending_request_id } =
            admit_of(&monitor, &binding("ignored"), r#"{"game_id":"game-1"}"#)
        else {
            panic!("first call asks");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::DenyAlways)
            .unwrap();
        let deny = monitor
            .list_entries()
            .into_iter()
            .find(|entry| entry.kind == "deny")
            .expect("stored denial")
            .id;
        let PermissionMutation::NeedsYou { needs_you_id, .. } =
            monitor.mutate_entry(&deny, "reset", &agent_caller())
        else {
            panic!("an agent's reset files a widen item");
        };
        let host = monitor.custody().unwrap();
        drop(monitor);
        // The state `reload_after_keychain_prompt` restores the queue in: the
        // profile's queue, an empty grant store.
        let unloaded = PermissionMonitor::from_arc(
            Arc::new(Mutex::new(GrantStore::default())),
            Some(dir.path().join("permission-audit.jsonl")),
            Some(dir.path().to_path_buf()),
            Some(host),
        );
        unloaded.restore_queue();
        assert_eq!(
            unloaded
                .host_records()
                .question(&needs_you_id)
                .and_then(|row| row.resolution),
            Some(NeedsYouResolution::Retired)
        );
        let decisions: Vec<String> = unloaded
            .audit_records()
            .into_iter()
            .filter(|fact| fact.kind == "needs_you")
            .map(|fact| fact.decision)
            .collect();
        assert!(
            decisions.iter().all(|d| d == "retired:host_restarted"),
            "only the restart rule closed anything: {decisions:?}"
        );
    }

    /// The Keychain reload runs inside a resolution that holds
    /// `needs_resolve`. Its retirement must not take that lock again: this
    /// fails within five seconds (instead of hanging CI) if it ever does. A
    /// guard: it also passes if the helper does nothing.
    #[test]
    fn reload_retirement_under_a_held_resolution_does_not_block() {
        let monitor = PermissionMonitor::ephemeral();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = Arc::clone(&monitor);
        std::thread::spawn(move || {
            let _resolving = worker.needs_resolve.lock().unwrap();
            worker.retire_after_reload(true);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok(),
            "the Keychain reload's retirement re-locked needs_resolve"
        );
    }

    /// The sweep checks the same trust as load: with untrusted stores (an
    /// integrity fault, an unreadable seal key) it retires nothing.
    #[test]
    fn the_expiry_sweep_retires_nothing_while_stores_are_untrusted() {
        let monitor = PermissionMonitor::ephemeral();
        monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::PermissionChange,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:test").unwrap(),
                ),
                resource: "chess.play".to_string(),
                summary: "names an entry the untrusted store lacks".to_string(),
                expires_at: None,
                run_tag: Some("allow:grant_quarantined".to_string()),
            })
            .unwrap();
        monitor.retire_trusted.store(false, Ordering::SeqCst);
        monitor.expire_needs_you();
        assert_eq!(open_permission_changes(&monitor).len(), 1);
    }

    /// A Retired item cancels a linked continuation with `ask_gone`; it never
    /// moves it to Running the way an approval does.
    #[test]
    fn a_retired_item_cancels_its_continuation() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let args = r#"{"pane_id":42,"text_fingerprint":"hash","operation_id":"retired-op"}"#;
        let fingerprint = fingerprint_args(args).unwrap();
        let mut base = binding(&fingerprint);
        base.target_type = TargetType::Capability;
        base.target_id = "pane.send".into();
        base.call_id = "pane-send".into();
        let Admission::Required { pending_request_id } = admit_of(&monitor, &base, args) else {
            panic!("approval needed")
        };
        monitor.update_continuation_on_needs_you(
            &pending_request_id,
            NeedsYouResolution::Retired,
            None,
            RunOutcome::Unblocked,
        );
        let record = monitor.host_records().run("retired-op").unwrap();
        assert_eq!(record.state, ContinuationState::Canceled);
        assert_eq!(record.run_outcome.as_deref(), Some("ask_gone"));
    }

    /// An "allow" on a stored denial that cannot be saved leaves the denial in
    /// place throughout, so a sweep never retires the live "reset" item
    /// naming it.
    #[test]
    fn a_failed_allow_swap_never_lets_the_sweep_retire_a_live_item() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let Admission::Required { pending_request_id } =
            admit_of(&monitor, &binding("ignored"), r#"{"game_id":"game-1"}"#)
        else {
            panic!("first call asks");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::DenyAlways)
            .unwrap();
        let deny = monitor
            .list_entries()
            .into_iter()
            .find(|entry| entry.kind == "deny")
            .expect("stored denial")
            .id;
        let PermissionMutation::NeedsYou { needs_you_id, .. } =
            monitor.mutate_entry(&deny, "reset", &agent_caller())
        else {
            panic!("an agent's reset files a widen item");
        };
        let _unreadable =
            crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        let swap = monitor.apply_mutation_for_test(&deny, "allow");
        assert!(
            matches!(swap, PermissionMutation::Rejected { .. }),
            "the save must fail: {swap:?}"
        );
        monitor.expire_needs_you();
        assert!(
            !monitor
                .retire_failed
                .lock()
                .unwrap()
                .contains(&needs_you_id),
            "no retirement of the live item was attempted"
        );
        assert_eq!(
            monitor.needs_you_of(&needs_you_id).unwrap().resolution,
            None,
            "the reset item for the standing denial is still open"
        );
    }

    /// A saved "allow" replaces the denial's id, so the widen item naming the
    /// old id is retired by the mutation itself (read without the sweep).
    #[test]
    fn a_saved_allow_swap_retires_the_items_naming_the_old_denial() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let Admission::Required { pending_request_id } =
            admit_of(&monitor, &binding("ignored"), r#"{"game_id":"game-1"}"#)
        else {
            panic!("first call asks");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::DenyAlways)
            .unwrap();
        let deny = monitor
            .list_entries()
            .into_iter()
            .find(|entry| entry.kind == "deny")
            .expect("stored denial")
            .id;
        let PermissionMutation::NeedsYou { needs_you_id, .. } =
            monitor.mutate_entry(&deny, "reset", &agent_caller())
        else {
            panic!("an agent's reset files a widen item");
        };
        let swap = monitor.apply_mutation_for_test(&deny, "allow");
        assert!(
            matches!(swap, PermissionMutation::Applied { .. }),
            "{swap:?}"
        );
        assert_eq!(
            // `needs_you_of`, not `get_needs_you`: that one sweeps first.
            monitor.needs_you_of(&needs_you_id).unwrap().resolution,
            Some(NeedsYouResolution::Retired)
        );
    }

    /// A retirement whose audit fails is not retried on every sweep.
    #[test]
    fn a_failed_retirement_is_not_retried_every_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let logs = crate::testing::test_log::capture();
        // An audit path that is a directory: every audit write fails.
        let monitor = PermissionMonitor::from_arc(
            Arc::new(Mutex::new(GrantStore::default())),
            Some(dir.path().to_path_buf()),
            None,
            None,
        );
        monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::PermissionChange,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:test").unwrap(),
                ),
                resource: "chess.play".to_string(),
                summary: "names a gone entry".to_string(),
                expires_at: None,
                run_tag: Some("allow:grant_gone".to_string()),
            })
            .unwrap();
        for _ in 0..5 {
            monitor.expire_needs_you();
        }
        let errors = logs
            .lines()
            .into_iter()
            .filter(|line| line.contains("could not retire permission change"))
            .count();
        assert_eq!(errors, 1, "one failure, not one per sweep");
    }

    #[test]
    fn pane_send_restart_before_decision_preserves_exact_retry() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let args = r#"{"pane_id":42,"text_fingerprint":"hash","operation_id":"waiting-restart"}"#;
        let fingerprint = fingerprint_args(args).unwrap();
        let mut base = binding(&fingerprint);
        let pane = PanePrincipal::for_test(7);
        base.actor = crate::broker::principal::Principal::Pane(pane.clone()).into();
        base.target_type = TargetType::Capability;
        base.target_id = "pane.send".into();
        base.call_id = "pane-send".into();
        let Admission::Required { pending_request_id } = admit_of(&monitor, &base, args) else {
            panic!("approval needed")
        };
        assert_eq!(
            monitor.host_records().run("waiting-restart").unwrap().state,
            ContinuationState::WaitingUser
        );
        drop(monitor);

        // Stint 1624: the old ask is gone; the exact retry is the
        // revalidation. The undispatched retry survives a second restart too.
        let restored = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_retired_at_restart(&restored, &pending_request_id);
        drop(restored);
        let restored = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(restored.show_pending(&pending_request_id).is_none());
        let record = restored.host_records().run("waiting-restart").unwrap();
        assert_eq!(record.state, ContinuationState::Paused);
        assert_eq!(record.run_outcome.as_deref(), Some("retry_required"));
        assert_eq!(record.resolution, None, "nothing was approved");
        let pane = PanePrincipal::for_test(7);
        base.actor = crate::broker::principal::Principal::Pane(pane.clone()).into();
        let Admission::Required {
            pending_request_id: renewed,
        } = admit_of(&restored, &base, args)
        else {
            panic!("the exact retry asks again");
        };
        assert_ne!(renewed, pending_request_id);
        restored
            .approve_pending(&renewed, ApprovalChoice::Once)
            .unwrap();
        assert!(matches!(
            admit_of(&restored, &base, args),
            Admission::Proceed { .. }
        ));
        assert!(matches!(
            restored
                .claim_pane_send("waiting-restart", &pane, 9, &fingerprint)
                .unwrap(),
            PaneSendClaim::Claimed(_)
        ));
        assert_eq!(
            restored
                .claim_pane_send("waiting-restart", &pane, 9, &fingerprint)
                .unwrap(),
            PaneSendClaim::OutcomeUnknown,
            "a durable dispatch marker must still prevent replay after execution may have started"
        );
    }

    #[test]
    fn pane_send_denial_after_timeout_is_terminal_in_reconciliation() {
        for via_socket in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            let args = r#"{"pane_id":42,"text_fingerprint":"hash","operation_id":"deny-detached"}"#;
            let mut base = binding(&fingerprint_args(args).unwrap());
            let pane = PanePrincipal::for_test(7);
            base.actor = crate::broker::principal::Principal::Pane(pane.clone()).into();
            base.target_type = TargetType::Capability;
            base.target_id = "pane.send".into();
            base.call_id = "pane-send".into();
            let Admission::Required { pending_request_id } = admit_of(&monitor, &base, args) else {
                panic!("approval needed")
            };
            monitor
                .detach_pane_send_waiter(&pane, "deny-detached", &pending_request_id)
                .unwrap();
            if via_socket {
                let receipt = monitor
                    .resolve_needs_you_from(&pending_request_id, false, ResolveSurface::Socket)
                    .unwrap();
                assert_eq!(receipt.run_outcome.as_str(), "canceled");
            } else {
                monitor
                    .approve_pending(&pending_request_id, ApprovalChoice::Deny)
                    .unwrap();
            }
            let record = monitor.host_records().run("deny-detached").unwrap();
            assert_eq!(record.state, ContinuationState::Canceled);
            assert_eq!(record.run_outcome.as_deref(), Some("canceled"));
            drop(monitor);
            let restored = PermissionMonitor::open_profile(dir.path()).unwrap();
            assert_eq!(
                restored
                    .host_records()
                    .run("deny-detached")
                    .unwrap()
                    .run_outcome
                    .as_deref(),
                Some("canceled")
            );
        }
    }

    #[test]
    fn detached_live_sender_recovers_only_its_own_legacy_rows_during_reload() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let args = r#"{"pane_id":42,"text_fingerprint":"hash","operation_id":"detached"}"#;
        let pane = PanePrincipal::for_test(7);
        let mut base = binding(&fingerprint_args(args).unwrap());
        base.actor = crate::broker::principal::Principal::Pane(pane.clone()).into();
        base.target_type = TargetType::Capability;
        base.target_id = "pane.send".into();
        let id = pending_of(admit_of(&monitor, &base, args));
        monitor
            .detach_pane_send_waiter(&pane, "detached", &id)
            .unwrap();
        let before = monitor.host_records().run(&id).unwrap();
        let legacy = RecordOwner::Legacy(pane.label().into());
        monitor
            .needs_you
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .actor = legacy.clone();
        monitor
            .continuations
            .lock()
            .unwrap()
            .get_mut(&before.run_id)
            .unwrap()
            .actor = legacy;
        monitor.persist_queue();
        monitor.persist_continuations();
        monitor.restore_queue();
        let original = monitor.records_for(&super::super::principal::Principal::Pane(pane));
        assert!(original.question(&id).is_some());
        assert_eq!(original.run("detached").unwrap(), before);
        let replacement = monitor.records_for(&super::super::principal::Principal::Pane(
            PanePrincipal::for_test(7),
        ));
        assert!(replacement.question(&id).is_none());
        assert!(replacement.run("detached").is_none());
    }

    #[test]
    fn delegated_run_grant_requires_its_run_and_original_requester() {
        use super::super::{principal::Principal, AgentRunScope};
        let monitor = PermissionMonitor::ephemeral();
        let workspace = tempfile::tempdir().unwrap();
        let first = PanePrincipal::for_test(7);
        let second = PanePrincipal::for_test(7);
        let named = Principal::agent("agent:worker").unwrap();
        let request = || AdmitRequest {
            call_id: "call",
            tool: "agents.admin",
            input_json: "{}",
            principal: &named,
            actor_scope: ActorScope::Workspace,
            trust_origin: "host",
            workspace_root: workspace.path(),
            context_id: 0,
            package_id: "agents",
            instance_id: 0,
            target_type: TargetType::HostTool,
        };
        let scope = |id: &str, pane: &PanePrincipal| AgentRunScope {
            id: id.to_owned(),
            parent: None,
            requester: RecordOwner::Pane(pane.clone()),
        };
        let original = scope("run-host-id", &first);
        let replacement = scope("run-host-id", &second);
        let grant = monitor
            .record_run_only_grant(
                workspace.path(),
                named.actor_id(),
                &original.id,
                "agents.admin",
                Some(&first),
            )
            .unwrap();
        assert!(
            matches!(monitor.admit_agent_run(request(), &original), Admission::Proceed { grant_id, .. } if grant_id == grant)
        );
        let second_pending = pending_of(monitor.admit_agent_run(request(), &replacement));
        assert!(monitor
            .records_for(&Principal::Pane(second))
            .question(&second_pending)
            .is_some());
        assert!(monitor
            .records_for(&Principal::Pane(first.clone()))
            .question(&second_pending)
            .is_none());
        assert!(matches!(
            monitor.admit_agent_run(request(), &scope("other-run", &first)),
            Admission::Required { .. }
        ));
        assert!(matches!(
            monitor.admit(request()),
            Admission::Required { .. }
        ));
        assert!(monitor
            .note_run_use(
                &RecordOwner::requester(&named),
                &replacement,
                "call",
                &grant,
                "",
                "",
                ""
            )
            .is_err());
        monitor
            .note_run_use(
                &RecordOwner::requester(&named),
                &original,
                "call",
                &grant,
                "",
                "",
                "",
            )
            .unwrap();
        assert!(monitor
            .records_for(&Principal::Pane(first))
            .audit()
            .iter()
            .any(|row| row.kind == "use" && row.grant_id == grant));
    }

    #[test]
    fn admitted_run_selects_the_decided_request_when_operation_ids_collide() {
        let monitor = PermissionMonitor::ephemeral();
        let base = binding("");
        let first = r#"{"game_id":"one","operation_id":"same"}"#;
        let second = r#"{"game_id":"two","operation_id":"same"}"#;
        let a = pending_of(admit_of(&monitor, &base, first));
        let b = pending_of(admit_of(&monitor, &base, second));
        assert!(monitor
            .records_for(base.actor.principal().unwrap())
            .run("same")
            .is_none());
        let before = monitor.host_records().run(&a).unwrap();
        monitor.approve_pending(&b, ApprovalChoice::Once).unwrap();
        let Ok(ToolAdmission {
            run: Some(handle),
            grant_id,
            fingerprint,
            ..
        }) = monitor.admit_tool(
            &request_of(&base, second),
            &crate::broker::permit::ToolSubject::Unbound(None),
        )
        else {
            panic!("the approved request must return its run");
        };
        assert_eq!(handle, monitor.host_records().run(&b).unwrap().handle());
        monitor
            .note_outcome(
                Some(&handle),
                &before.actor,
                "call",
                &grant_id,
                &fingerprint,
                "two",
                "same",
                "ok",
                "",
                "",
            )
            .unwrap();
        assert_eq!(monitor.host_records().run(&a).unwrap(), before);
        assert_eq!(
            monitor.host_records().run(&b).unwrap().state,
            ContinuationState::Completed
        );
    }

    #[test]
    fn detached_pane_send_restart_reports_authority_must_be_rechecked() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let args = r#"{"pane_id":42,"text_fingerprint":"hash","operation_id":"send-restart"}"#;
        let mut base = binding(&fingerprint_args(args).unwrap());
        let pane = PanePrincipal::for_test(7);
        base.actor = crate::broker::principal::Principal::Pane(pane.clone()).into();
        base.target_type = TargetType::Capability;
        base.target_id = "pane.send".into();
        base.call_id = "pane-send".into();
        let Admission::Required { pending_request_id } = admit_of(&monitor, &base, args) else {
            panic!("approval needed")
        };
        monitor
            .detach_pane_send_waiter(&pane, "send-restart", &pending_request_id)
            .unwrap();
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Once)
            .unwrap();
        drop(monitor);

        let restored = PermissionMonitor::open_profile(dir.path()).unwrap();
        let continuation = restored.host_records().run("send-restart").unwrap();
        assert_eq!(continuation.state, ContinuationState::Paused);
        assert_eq!(
            continuation.run_outcome.as_deref(),
            Some("retry_requires_authorization_check")
        );
        drop(restored);
        let restored = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_eq!(
            restored
                .host_records()
                .run("send-restart")
                .unwrap()
                .run_outcome
                .as_deref(),
            Some("retry_requires_authorization_check")
        );
        let pane = PanePrincipal::for_test(7);
        base.actor = crate::broker::principal::Principal::Pane(pane.clone()).into();
        let Admission::Required {
            pending_request_id: renewed,
        } = admit_of(&restored, &base, args)
        else {
            panic!("an ephemeral Once grant cannot survive host restart");
        };
        assert_ne!(renewed, pending_request_id);
        let waiting = restored
            .records_for(&super::super::principal::Principal::Pane(pane))
            .run("send-restart")
            .unwrap();
        assert_eq!(waiting.needs_you_id.as_deref(), Some(renewed.as_str()));
        assert_eq!(waiting.state, ContinuationState::WaitingUser);
        assert_eq!(waiting.resolution, None);
    }

    #[test]
    fn pane_send_claim_is_durable_and_fails_closed_on_persistence_error() {
        let pane = PanePrincipal::for_test(1);
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(matches!(
            monitor.claim_pane_send("send-1", &pane, 2, "fp-1").unwrap(),
            PaneSendClaim::Claimed(_)
        ));
        drop(monitor);
        let restored = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_eq!(
            restored
                .claim_pane_send("send-1", &pane, 2, "fp-1")
                .unwrap(),
            PaneSendClaim::OutcomeUnknown,
            "a crash after claiming must never cause an automatic replay"
        );
        assert_eq!(
            restored
                .claim_pane_send("send-1", &pane, 2, "other")
                .unwrap(),
            PaneSendClaim::Conflict
        );
        assert!(matches!(
            restored
                .claim_pane_send("send-done", &pane, 2, "fp-done")
                .unwrap(),
            PaneSendClaim::Claimed(_)
        ));
        restored
            .complete_continuation(
                &restored.host_records().run("send-done").unwrap().handle(),
                ContinuationState::Completed,
                None,
            )
            .unwrap();
        drop(restored);
        let completed = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_eq!(
            completed
                .claim_pane_send("send-done", &pane, 2, "fp-done")
                .unwrap(),
            PaneSendClaim::Completed,
            "a completed operation remains deduplicated after restart"
        );

        let broken = tempfile::tempdir().unwrap();
        let unavailable = PermissionMonitor::open_profile(broken.path()).unwrap();
        let path = broken.path().join("host").join("continuations.json");
        std::fs::create_dir_all(&path).unwrap();
        assert!(unavailable
            .claim_pane_send("send-2", &pane, 2, "fp-2")
            .is_err());
        assert!(
            unavailable.host_records().run("send-2").is_none(),
            "a failed claim cannot permit dispatch"
        );
    }

    #[test]
    fn sealed_audit_restores_legacy_history_and_exact_pane_owners() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("permission-audit.jsonl");
        let before = PermissionMonitor::open_profile(profile.path()).unwrap();
        let pane = super::super::principal::Principal::Pane(PanePrincipal::for_test(7));
        let replacement = super::super::principal::Principal::Pane(PanePrincipal::for_test(7));
        before.note_denial(
            &RecordOwner::requester(&pane),
            "current-call",
            "",
            "",
            "deny",
        );
        let mut legacy = serde_json::to_value(before.audit_records().last().unwrap()).unwrap();
        legacy["call_id"] = serde_json::json!("legacy-call");
        assert_eq!(legacy["actor"], "pane:7");
        super::super::seal::append_audit(&before.custody().unwrap(), &path, &legacy).unwrap();
        drop(before);
        let restored = PermissionMonitor::open_profile(profile.path()).unwrap();
        assert!(restored
            .host_records()
            .audit()
            .iter()
            .any(|row| row.call_id == "legacy-call"));
        let own = restored.records_for(&pane).audit();
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].call_id, "current-call");
        assert!(restored.records_for(&replacement).audit().is_empty());
    }

    #[test]
    fn sealed_audit_restores_legacy_markers_as_host_history() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("permission-audit.jsonl");
        // These marker payloads were written directly by the seal layer.
        let migration = serde_json::json!({
            "kind": "legacy_migration",
            "actor": "host",
            "decision": "migrated legacy unsealed permission-audit.jsonl",
        });
        let rotation = serde_json::json!({
            "kind": "key_rotation",
            "actor": "host",
            "decision": "grants_reset",
            "summary": "previous grants could not be verified after the seal key was rotated",
        });
        for row in [&migration, &rotation] {
            super::super::seal::append_audit(TEST_HOST, &path, row).unwrap();
        }
        super::super::seal::verify_audit(TEST_HOST, &path).unwrap();

        let logs = crate::testing::test_log::capture();
        let restored = PermissionMonitor::open_profile(profile.path()).unwrap();
        let rows = restored.host_records().audit();
        assert_eq!(rows.len(), 2, "startup logs: {:?}", logs.records());
        for (row, payload) in rows.iter().zip([migration, rotation]) {
            assert_eq!(row.kind, payload["kind"]);
            assert_eq!(row.decision, payload["decision"]);
            assert_eq!(row.actor, RecordOwner::Legacy("host".into()));
            assert!(row.call_id.is_empty());
        }
    }

    #[test]
    fn sealed_audit_restore_warns_with_sequence_and_reason() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("permission-audit.jsonl");
        let before = PermissionMonitor::open_profile(profile.path()).unwrap();
        before.note_denial(
            &RecordOwner::Host("host".into()),
            "valid-call",
            "",
            "",
            "deny",
        );
        let incomplete = serde_json::json!({
            "kind": "outcome",
            "actor": "pane:7",
            "decision": "ok",
        });
        super::super::seal::append_audit(TEST_HOST, &path, &incomplete).unwrap();
        super::super::seal::verify_audit(TEST_HOST, &path).unwrap();
        super::super::integrity::mark_clean_shutdown(profile.path());
        drop(before);

        let logs = crate::testing::test_log::capture();
        let restored = PermissionMonitor::open_profile(profile.path()).unwrap();
        let rows = restored.host_records().audit();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].call_id, "valid-call");
        let records = logs.records();
        assert!(
            records
                .iter()
                .any(|(level, message)| *level == log::Level::Warn
                    && message == "permission_monitor: skipped undecodable sealed audit fact seq=2: unknown record shape"),
            "missing decode warning for the second sealed row: {records:?}"
        );
    }

    #[test]
    fn sealed_audit_restore_does_not_log_decision_values() {
        const SENTINEL_DECISION: u64 = 983_476_251;

        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("permission-audit.jsonl");
        let before = PermissionMonitor::open_profile(profile.path()).unwrap();
        before.note_denial(
            &RecordOwner::Host("host".into()),
            "valid-call",
            "",
            "",
            "deny",
        );
        let mut malformed = serde_json::to_value(&before.audit_records()[0]).unwrap();
        malformed["decision"] = serde_json::json!(SENTINEL_DECISION);
        super::super::seal::append_audit(TEST_HOST, &path, &malformed).unwrap();
        super::super::seal::verify_audit(TEST_HOST, &path).unwrap();
        super::super::integrity::mark_clean_shutdown(profile.path());
        drop(before);

        let logs = crate::testing::test_log::capture();
        let restored = PermissionMonitor::open_profile(profile.path()).unwrap();
        let rows = restored.host_records().audit();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].call_id, "valid-call");

        let records = logs.records();
        let sentinel = SENTINEL_DECISION.to_string();
        assert!(
            records
                .iter()
                .all(|(_, message)| !message.contains(&sentinel)),
            "restore logs disclosed the decision value"
        );
        assert!(records.iter().any(|(level, message)| {
            *level == log::Level::Warn
                && message
                    .starts_with("permission_monitor: skipped undecodable sealed audit fact seq=2:")
        }));
    }

    #[test]
    fn pane_disk_pending_approval_once_session_and_tool() {
        use crate::broker::principal::Principal;
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let pane = PanePrincipal::for_test(7);
        let mut base = binding("unused");
        base.actor = Principal::Pane(pane.clone()).into();
        let ask = |monitor: &PermissionMonitor, base: &ExactBinding, args: &str| {
            let Admission::Required { pending_request_id } = admit_of(monitor, base, args) else {
                panic!("expected a pending approval");
            };
            pending_request_id
        };
        for (choice, game) in [
            (ApprovalChoice::Once, "once"),
            (ApprovalChoice::Session, "session"),
            (ApprovalChoice::AllowTool, "tool"),
        ] {
            let args = format!(r#"{{"game_id":"{game}","move":"first"}}"#);
            let pending = ask(&monitor, &base, &args);
            assert!(monitor
                .approve_pending(&pending, ApprovalChoice::Always)
                .is_err());
            monitor.approve_pending(&pending, choice).unwrap();
            let Admission::Proceed { grant_id, .. } = admit_of(&monitor, &base, &args) else {
                panic!("{choice:?} should allow the request");
            };
            if choice == ApprovalChoice::Once {
                monitor.consume_once(&grant_id, None);
                ask(&monitor, &base, &args);
            } else if choice == ApprovalChoice::AllowTool {
                assert!(matches!(
                    admit_of(&monitor, &base, r#"{"game_id":"tool","move":"second"}"#),
                    Admission::Proceed { .. },
                ));
            }
        }
        monitor.seed_grants_for_test(
            [crate::broker::plugin_disk_control(dir.path())],
            TestGrantSeed::Seal,
        );
        crate::broker::assert_plugin_only_on_disk(dir.path());

        let args = r#"{"game_id":"late"}"#;
        let late = ask(&monitor, &base, args);
        monitor.retire_pane(&pane);
        assert!(monitor
            .approve_pending(&late, ApprovalChoice::Session)
            .is_err());
        assert!(monitor
            .store()
            .records()
            .iter()
            .all(|row| row.owner().pane().is_none()));
        assert!(matches!(
            admit_of(&monitor, &base, args),
            Admission::Denied { .. }
        ));
        base.actor = Principal::Pane(PanePrincipal::for_test(7)).into();
        let replacement = ask(&monitor, &base, r#"{"game_id":"session","move":"first"}"#);
        drop(monitor);
        let restored = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_retired_at_restart(&restored, &replacement);
        assert_eq!(restored.store().records().len(), 1);
        assert_eq!(restored.store().records()[0].actor.id(), "durability-probe");
        ask(&restored, &base, args);
    }

    #[test]
    fn pane_disk_widening_defaults_to_the_pane_lifetime() {
        use crate::broker::principal::Principal;
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let pane = PanePrincipal::for_test(7);
        let mut binding = binding("unused");
        binding.actor = Principal::Pane(pane.clone()).into();
        let args = r#"{"game_id":"widen"}"#;
        let Admission::Required { pending_request_id } = admit_of(&monitor, &binding, args) else {
            panic!("expected a pending approval");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::DenyAlways)
            .unwrap();
        let entry = monitor
            .host_records()
            .entries()
            .into_iter()
            .find(|row| row.kind == "deny")
            .unwrap();
        let PermissionMutation::NeedsYou { needs_you_id, .. } =
            monitor.mutate_entry(&entry.id, "allow", &human_caller())
        else {
            panic!("widening asks the desktop");
        };
        monitor
            .resolve_needs_you_for_test(&needs_you_id, true)
            .unwrap();
        assert!(matches!(
            admit_of(&monitor, &binding, args),
            Admission::Proceed { .. }
        ));
        let entry = monitor
            .host_records()
            .entries()
            .into_iter()
            .find(|row| row.kind == "allow")
            .unwrap();
        assert_eq!(entry.duration, "pane");
        monitor.seed_grants_for_test(
            [crate::broker::plugin_disk_control(dir.path())],
            TestGrantSeed::Seal,
        );
        crate::broker::assert_plugin_only_on_disk(dir.path());
        monitor.retire_pane(&pane);
        assert!(monitor
            .records_for(&Principal::Pane(pane))
            .entries()
            .is_empty());
        assert!(matches!(
            admit_of(&monitor, &binding, args),
            Admission::Denied { .. }
        ));
    }

    #[test]
    fn pane_disk_needs_you_grant_with_pane_operation_tag() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let pane = PanePrincipal::for_test(7);
        let id = monitor
            .record_pane_session_grant(dir.path(), &pane, "agents.ping")
            .unwrap();
        assert!(monitor
            .store()
            .records()
            .iter()
            .any(|row| row.grant_id == id
                && row.bound_operation_id.as_deref() == Some(pane.actor_id())));
        monitor.seed_grants_for_test(
            [crate::broker::plugin_disk_control(dir.path())],
            TestGrantSeed::Seal,
        );
        crate::broker::assert_plugin_only_on_disk(dir.path());
        monitor.retire_pane(&pane);
        assert!(monitor
            .record_pane_session_grant(dir.path(), &pane, "agents.ping")
            .is_err());
    }

    #[test]
    fn pane_disk_run_grant_is_excluded_by_its_requester() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let pane = PanePrincipal::for_test(7);
        let id = monitor
            .record_run_only_grant(
                dir.path(),
                "named-agent",
                "run-1",
                "agents.ping",
                Some(&pane),
            )
            .unwrap();
        {
            let mut store = monitor.store();
            let row = store
                .records_mut()
                .iter_mut()
                .find(|row| row.grant_id == id)
                .unwrap();
            assert_eq!(row.actor.kind(), ActorType::Agent);
            assert_eq!(row.owner().pane(), Some(&pane));
            // Make the requester the only property excluding this row.
            row.duration = GrantDuration::Always;
            row.source = GrantSource::User;
            row.session_id = None;
        }
        monitor.seed_grants_for_test(
            [crate::broker::plugin_disk_control(dir.path())],
            TestGrantSeed::Seal,
        );
        crate::broker::assert_plugin_only_on_disk(dir.path());
        monitor.retire_pane(&pane);
        assert!(!monitor
            .store()
            .records()
            .iter()
            .any(|row| row.grant_id == id));
    }

    #[test]
    fn pane_disk_standing_denial_survives_unrelated_plugin_approval_only_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let args = r#"{"operation_id":"shared","game_id":"game"}"#;
        let mut base = binding(&fingerprint_args(args).unwrap());
        base.actor = crate::broker::principal::Principal::Pane(PanePrincipal::for_test(7)).into();
        let Admission::Required { pending_request_id } = admit_of(&monitor, &base, args) else {
            panic!("first consent")
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::DenyAlways)
            .unwrap();
        assert!(
            monitor
                .store()
                .records()
                .iter()
                .all(|record| record.duration == GrantDuration::Session),
            "a pane's standing denial is held for the session"
        );
        assert!(matches!(
            admit_of(&monitor, &base, args),
            Admission::Denied { .. }
        ));
        let mut plugin = base.clone();
        plugin.actor = crate::broker::principal::Principal::plugin("durability-probe", None).into();
        let Admission::Required { pending_request_id } = admit_of(&monitor, &plugin, args) else {
            panic!("plugin consent")
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Always)
            .unwrap();
        crate::broker::assert_plugin_only_on_disk(dir.path());
        assert!(matches!(
            admit_of(&monitor, &base, args),
            Admission::Denied { .. }
        ));
    }

    #[test]
    fn grant_binding_and_lifetime_matrix() {
        let args_a =
            r#"{"game_id":"game-1","move":"e2e4","expected_revision":0,"operation_id":"op-1"}"#;
        let args_b =
            r#"{"move":"e2e4","operation_id":"op-1","expected_revision":0,"game_id":"game-1"}"#;
        let fp = fingerprint_args(args_a).unwrap();
        assert_eq!(
            fp,
            fingerprint_args(args_b).unwrap(),
            "key order is insignificant"
        );
        assert_ne!(
            fp,
            fingerprint_args(
                r#"{"game_id":"game-1","move":"e2e4 ","expected_revision":0,"operation_id":"op-1"}"#
            )
            .unwrap(),
            "string whitespace is significant"
        );
        assert_ne!(
            fingerprint_args("{\"n\":1}").unwrap(),
            fingerprint_args("{\"n\":1.0}").unwrap(),
            "numeric lexemes are significant"
        );
        assert!(
            fingerprint_args(r#"{"a":1,"a":2}"#).is_err(),
            "duplicate keys rejected"
        );

        let monitor = PermissionMonitor::ephemeral();
        let mut base = binding(&fp);
        base.session_id = Some(monitor.session_id().to_string());
        // Schema-0 broad grant does not authorize.
        monitor.store().record(GrantRecord {
            actor: base.actor.clone(),
            actor_scope: ActorScope::User,
            workspace_root: None,
            target_type: TargetType::PluginConnector,
            target_id: "chess.play".to_string(),
            resource_scope: ResourceScope::Global,
            resource_id: None,
            decision: Decision::Allow,
            duration: GrantDuration::Always,
            source: GrantSource::User,
            created_at: 0,
            expires_at: None,
            ..GrantRecord::unbound()
        });
        assert!(matches!(
            admit_of(&monitor, &base, args_a),
            Admission::Required { .. }
        ));

        let mut record = GrantRecord::from_binding(
            &base,
            Decision::Allow,
            GrantDuration::Always,
            GrantSource::User,
            "g1",
        );
        record.expires_at = Some(crate::platform::clock::now_secs() as i64 + 3600);
        monitor.store().record(record);
        assert!(matches!(
            admit_of(&monitor, &base, args_a),
            Admission::Proceed { .. }
        ));

        let mut wrong = base.clone();
        wrong.actor = crate::broker::principal::Principal::agent("agent:other")
            .unwrap()
            .into();
        assert!(matches!(
            admit_of(&monitor, &wrong, args_a),
            Admission::Required { .. } | Admission::Denied { .. }
        ));
        wrong.actor = base.actor.clone();
        wrong.resource_id = Some("game-2".into());
        // resource comes from args, so pass a different game id
        let other_game =
            r#"{"game_id":"game-2","move":"e2e4","expected_revision":0,"operation_id":"op-1"}"#;
        assert!(matches!(
            admit_of(&monitor, &base, other_game),
            Admission::Required { .. }
        ));
        let changed =
            r#"{"game_id":"game-1","move":"d2d4","expected_revision":0,"operation_id":"op-1"}"#;
        assert!(matches!(
            admit_of(&monitor, &base, changed),
            Admission::Required { .. }
        ));

        // Expiry.
        let mut expired = GrantRecord::from_binding(
            &base,
            Decision::Allow,
            GrantDuration::Always,
            GrantSource::User,
            "g-exp",
        );
        expired.expires_at = Some(crate::platform::clock::now_secs() as i64 - 5);
        expired.args_fingerprint = fingerprint_args(changed).unwrap();
        expired.resource_id = Some("game-1".into());
        monitor.store().record(expired);
        assert!(matches!(
            admit_of(&monitor, &base, changed),
            Admission::Required { .. }
        ));

        // Session mismatch.
        let session_args =
            r#"{"game_id":"game-1","move":"a2a3","expected_revision":0,"operation_id":"op-s"}"#;
        let mut session_binding = base.clone();
        session_binding.args_fingerprint = fingerprint_args(session_args).unwrap();
        session_binding.session_id = Some("other-session".into());
        let mut session_grant = GrantRecord::from_binding(
            &session_binding,
            Decision::Allow,
            GrantDuration::Session,
            GrantSource::Session,
            "g-sess",
        );
        session_grant.session_id = Some("other-session".into());
        monitor.store().record(session_grant);
        assert!(
            matches!(
                admit_of(&monitor, &base, session_args),
                Admission::Required { .. }
            ),
            "a session grant for a different session must not match"
        );

        // Once: second distinct operation does not reuse it.
        let once_args =
            r#"{"game_id":"game-1","move":"b2b3","expected_revision":0,"operation_id":"op-once"}"#;
        let once_fp = fingerprint_args(once_args).unwrap();
        let mut once_binding = base.clone();
        once_binding.args_fingerprint = once_fp.clone();
        once_binding.session_id = Some(monitor.session_id().to_string());
        monitor.store().record(GrantRecord::from_binding(
            &once_binding,
            Decision::Allow,
            GrantDuration::Once,
            GrantSource::Session,
            "g-once",
        ));
        assert!(matches!(
            admit_of(&monitor, &once_binding, once_args),
            Admission::Proceed { .. }
        ));
        monitor.consume_once("g-once", Some("op-once"));
        assert!(
            matches!(
                admit_of(&monitor, &once_binding, once_args),
                Admission::Proceed { .. }
            ),
            "the same operation id recovers the original receipt"
        );
        let fresh_once = r#"{"game_id":"game-1","move":"b2b3","expected_revision":0,"operation_id":"op-once-2"}"#;
        assert!(
            matches!(
                admit_of(&monitor, &once_binding, fresh_once),
                Admission::Required { .. } | Admission::Denied { .. }
            ),
            "a consumed one-shot does not authorize a different operation"
        );

        // Revoke wins before a new commit.
        let hold = monitor.hold_admission();
        let worker = monitor.clone_for_test();
        let fp_for_worker = fp.clone();
        let handle = thread::spawn(move || {
            worker.note_use(
                &crate::broker::principal::RecordOwner::stored(
                    crate::broker::ActorType::Agent,
                    "agent:chess",
                ),
                "c",
                "g1",
                &fp_for_worker,
                "game-1",
                "op-1",
            )
        });
        thread::sleep(Duration::from_millis(40));
        assert!(monitor
            .revoke_while_held(&hold, "g1")
            .expect("revoke saved"));
        drop(hold);
        let result = handle.join().unwrap();
        assert!(
            result.is_err(),
            "no new commit starts after revoke wins: {result:?}"
        );
        monitor.fail_audit(true);
        assert!(monitor
            .note_outcome(
                None,
                &crate::broker::principal::RecordOwner::stored(
                    crate::broker::ActorType::Agent,
                    "agent:chess"
                ),
                "c2",
                "g1",
                &fp,
                "game-1",
                "op-1",
                "ok",
                "0",
                "1"
            )
            .is_err());
        monitor.fail_audit(false);
        let _ = monitor.list_pending();
        let _ = monitor.audit_records();
    }

    #[test]
    fn needs_you_click_approval_resolves_once_and_the_tool_proceeds() {
        let monitor = PermissionMonitor::ephemeral();
        let args =
            r#"{"game_id":"game-1","move":"e2e4","expected_revision":0,"operation_id":"op-1"}"#;
        let mut base = binding(&fingerprint_args(args).unwrap());
        base.session_id = Some(monitor.session_id().to_string());
        let Admission::Required { pending_request_id } = admit_of(&monitor, &base, args) else {
            panic!("a click approval must be filed");
        };
        let open = monitor.host_records().questions(true);
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!(open[0].id, pending_request_id);
        assert_eq!(open[0].kind, NeedsYouKind::ApprovalClick);
        assert!(open[0].resolution.is_none());
        assert!(open[0].expires_at.is_none());
        assert_eq!(open[0].actor.stored_id(), base.actor.id());
        assert_eq!(open[0].resource, "game-1");
        assert_eq!(open[0].run_tag.as_deref(), Some(base.call_id.as_str()));
        monitor.set_now_for_test(9_000_000_000);
        assert_eq!(
            monitor.host_records().questions(true).len(),
            1,
            "click items do not expire"
        );
        let receipt = monitor
            .resolve_needs_you_for_test(&pending_request_id, true)
            .unwrap();
        assert!(!receipt.already);
        assert_eq!(receipt.resolution, NeedsYouResolution::Approved);
        assert!(monitor.host_records().questions(true).is_empty());
        assert!(
            matches!(admit_of(&monitor, &base, args), Admission::Proceed { .. }),
            "the approved tool proceeds"
        );
        assert_eq!(needs_you_decisions(&monitor, "approved"), 1);
        let again = monitor
            .resolve_needs_you_for_test(&pending_request_id, false)
            .unwrap();
        assert!(again.already);
        assert_eq!(again.resolution, NeedsYouResolution::Approved);
        assert_eq!(needs_you_decisions(&monitor, "approved"), 1);
        assert_eq!(needs_you_decisions(&monitor, "denied"), 0);
    }

    /// One Python consent request (stint 1489) from `pane` for `request`.
    fn plugin_capability_admit(
        monitor: &PermissionMonitor,
        ws: &Path,
        pane: u64,
        input: &str,
    ) -> Admission {
        monitor.admit_plugin_capability(
            AdmitRequest {
                call_id: "pycap_test",
                tool: "net.http",
                input_json: input,
                principal: &crate::broker::principal::Principal::plugin_in_pane("probe", pane),
                actor_scope: ActorScope::User,
                trust_origin: "host",
                workspace_root: ws,
                context_id: pane + 100,
                package_id: "",
                instance_id: pane,
                target_type: TargetType::Capability,
            },
            &crate::broker::ask::Ask::capability("net.http", Some("api.example")),
        )
    }

    fn pending_of(admission: Admission) -> String {
        match admission {
            Admission::Required { pending_request_id } => pending_request_id,
            Admission::Proceed { .. } => panic!("expected an ask, got Proceed"),
            Admission::Denied { code } => panic!("expected an ask, got Denied({code})"),
        }
    }

    /// Stint 1489: "Grant once" from a plugin covers the one request it was
    /// shown for, in its pane, and is spent by the first admission.
    #[test]
    fn plugin_once_grant_is_bound_to_the_request_and_consumed() {
        let monitor = PermissionMonitor::ephemeral();
        let ws = tempfile::tempdir().unwrap();
        let shown = r#"{"host_scope":"api.example","request":"fp-a"}"#;
        let other = r#"{"host_scope":"api.example","request":"fp-b"}"#;
        let pending = pending_of(plugin_capability_admit(&monitor, ws.path(), 4, shown));
        monitor
            .approve_pending(&pending, ApprovalChoice::Once)
            .unwrap();
        assert!(
            matches!(
                plugin_capability_admit(&monitor, ws.path(), 4, other),
                Admission::Required { .. }
            ),
            "a different request is not covered"
        );
        assert!(
            matches!(
                plugin_capability_admit(&monitor, ws.path(), 5, shown),
                Admission::Required { .. }
            ),
            "another pane is not covered"
        );
        let Admission::Proceed { grant_id, .. } =
            plugin_capability_admit(&monitor, ws.path(), 4, shown)
        else {
            panic!("the shown request proceeds");
        };
        monitor.consume_once(&grant_id, None);
        assert!(
            matches!(
                plugin_capability_admit(&monitor, ws.path(), 4, shown),
                Admission::Required { .. }
            ),
            "the once grant is spent"
        );
    }

    /// Stint 1489: "Always allow" in one pane settles every waiting ask it
    /// answers in other panes (same host list), records the resolution and
    /// closes their Needs-you items; an ask for another host list keeps
    /// waiting. "Always deny" settles its siblings as denied.
    #[test]
    fn standing_decision_settles_covered_pendings() {
        let monitor = PermissionMonitor::ephemeral();
        let ws = tempfile::tempdir().unwrap();
        let input = |scope: &str, request: &str| {
            format!(r#"{{"host_scope":"{scope}","request":"{request}"}}"#)
        };
        let a = pending_of(plugin_capability_admit(
            &monitor,
            ws.path(),
            4,
            &input("api.example", "fp-a"),
        ));
        let b = pending_of(plugin_capability_admit(
            &monitor,
            ws.path(),
            5,
            &input("api.example", "fp-b"),
        ));
        let wider = pending_of(plugin_capability_admit(
            &monitor,
            ws.path(),
            6,
            &input("*", "fp-a"),
        ));
        assert_eq!(
            monitor
                .host_records()
                .question(&a)
                .and_then(|item| item.details)
                .and_then(|d| d.pane_id),
            Some(4),
            "a plugin ask belongs to its pane"
        );

        monitor.approve_pending(&a, ApprovalChoice::Always).unwrap();
        assert!(
            monitor.show_pending(&b).is_none(),
            "the covered ask is settled"
        );
        assert_eq!(
            monitor.approval_resolution(&b),
            Some(ApprovalChoice::Always)
        );
        assert_eq!(
            monitor
                .host_records()
                .question(&b)
                .and_then(|item| item.resolution),
            Some(NeedsYouResolution::Approved)
        );
        assert!(
            monitor.show_pending(&wider).is_some(),
            "another host list still asks"
        );
        assert!(matches!(
            plugin_capability_admit(&monitor, ws.path(), 5, &input("api.example", "fp-b")),
            Admission::Proceed { .. }
        ));

        let c = pending_of(plugin_capability_admit(
            &monitor,
            ws.path(),
            7,
            &input("*", "fp-c"),
        ));
        monitor
            .approve_pending(&wider, ApprovalChoice::DenyAlways)
            .unwrap();
        assert_eq!(
            monitor.approval_resolution(&c),
            Some(ApprovalChoice::DenyAlways)
        );
        assert_eq!(
            monitor
                .host_records()
                .question(&c)
                .and_then(|item| item.resolution),
            Some(NeedsYouResolution::Denied)
        );
        assert!(matches!(
            plugin_capability_admit(&monitor, ws.path(), 8, &input("*", "fp-d")),
            Admission::Denied { .. }
        ));
    }

    /// Stint 1716: a revoke whose removal cannot be saved stays in effect, the
    /// caller is told it may come back, and the next save of anything makes
    /// the disk match.
    #[test]
    fn a_revoke_that_cannot_be_saved_is_live_and_reported() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let pending = pending_of(plugin_capability_admit(
            &monitor,
            ws.path(),
            4,
            r#"{"host_scope":"api.example","request":"fp-a"}"#,
        ));
        monitor
            .approve_pending(&pending, ApprovalChoice::Always)
            .unwrap();
        let grant = monitor
            .list_entries()
            .into_iter()
            .find(|entry| entry.kind == "allow" && entry.actor_id == "probe")
            .expect("the always grant");
        let saved = std::fs::read(dir.path().join("grants.toml")).unwrap();

        make_grants_unwritable(dir.path());
        let outcome = monitor.mutate_entry(&grant.id, "revoke", &human_caller());
        assert!(
            matches!(&outcome, PermissionMutation::Rejected { error, .. }
                if error.contains("Revoked now")
                    && error.contains("could not be saved")
                    && error.contains("may come back after a restart")),
            "{outcome:?}"
        );
        assert!(
            !monitor
                .list_entries()
                .iter()
                .any(|entry| entry.id == grant.id),
            "the revoke holds in memory"
        );
        assert!(matches!(
            plugin_capability_admit(
                &monitor,
                ws.path(),
                5,
                r#"{"host_scope":"api.example","request":"fp-b"}"#
            ),
            Admission::Required { .. }
        ));
        assert!(
            sealed_audit_facts(dir.path()).iter().any(|fact| {
                fact["kind"] == "revoke"
                    && fact["grant_id"] == grant.id.as_str()
                    && fact["decision"] == "revoked_not_saved"
            }),
            "the audit log names the live revoke"
        );
        let on_disk = || {
            GrantStore::load_or_default(dir.path())
                .unwrap()
                .records()
                .iter()
                .any(|row| row.grant_id == grant.id)
        };
        std::fs::remove_dir(dir.path().join("grants.toml")).unwrap();
        std::fs::write(dir.path().join("grants.toml"), saved).unwrap();
        assert!(on_disk(), "the last seal still holds the row");
        let evidence = DecisionEvidence::for_test("unrelated", "allow");
        monitor
            .grant_capability_id(
                evidence.admit("unrelated", "allow").unwrap(),
                "unrelated",
                "",
                ws.path(),
                "timer",
                Decision::Allow,
            )
            .unwrap();
        assert!(!on_disk(), "an unrelated save wrote the earlier revoke");
    }

    /// Stint 1622: a plugin ask retired while the queue cannot be saved is
    /// still on disk, but its guest ended with that host, so a reopened
    /// monitor closes it as retired and nothing can approve it. An agent ask
    /// in the same file is restored open.
    #[test]
    fn a_retired_plugin_ask_whose_save_failed_is_not_approvable_after_restart() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let ask = pending_of(plugin_capability_admit(
            &monitor,
            ws.path(),
            4,
            r#"{"host_scope":"api.example","request":"fp-a"}"#,
        ));
        let Admission::Required {
            pending_request_id: agent_ask,
        } = admit_of(&monitor, &binding("ignored"), r#"{"game_id":"game-1"}"#)
        else {
            panic!("the agent call asks");
        };
        let queue =
            crate::broker::needs_you_store::host_private_dir(dir.path()).join("needs-you.json");
        let saved = std::fs::read(&queue).unwrap();
        {
            let _unsealable =
                crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
            monitor
                .host_records()
                .retire_pending(std::slice::from_ref(&ask));
        }
        assert_eq!(
            std::fs::read(&queue).unwrap(),
            saved,
            "the retirement was not saved"
        );
        assert!(monitor.approve_pending(&ask, ApprovalChoice::Once).is_err());
        drop(monitor);

        let reopened = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(reopened.show_pending(&ask).is_none(), "no pending row");
        assert_eq!(
            reopened
                .host_records()
                .question(&ask)
                .and_then(|row| row.resolution),
            Some(NeedsYouResolution::Retired)
        );
        assert!(
            reopened
                .approve_pending(&ask, ApprovalChoice::Always)
                .is_err(),
            "a retired ask cannot be approved after restart"
        );
        // Stint 1624: an agent ask never retired is not restored open either.
        assert_retired_at_restart(&reopened, &agent_ask);
    }

    /// Stint 1624: what restore leaves of an authority item. "Not
    /// approvable": no pending row, approval refused, closed as retired.
    fn assert_retired_at_restart(monitor: &PermissionMonitor, id: &str) {
        assert!(monitor.show_pending(id).is_none(), "{id}: no pending row");
        assert!(
            monitor.approve_pending(id, ApprovalChoice::Always).is_err(),
            "{id}: approval refused"
        );
        assert_eq!(
            monitor
                .host_records()
                .question(id)
                .and_then(|row| row.resolution),
            Some(NeedsYouResolution::Retired),
            "{id}: closed as retired"
        );
    }

    /// Fail every queue save, leaving audit and grants writable: the save
    /// writes `needs-you.tmp` first, and a directory there cannot be opened.
    fn block_queue_saves(profile: &Path) -> PathBuf {
        let blocker =
            crate::broker::needs_you_store::host_private_dir(profile).join("needs-you.tmp");
        std::fs::create_dir_all(&blocker).unwrap();
        blocker
    }

    fn queue_path(profile: &Path) -> PathBuf {
        crate::broker::needs_you_store::host_private_dir(profile).join("needs-you.json")
    }

    /// Stint 1624, test first: an agent ask retired while the queue cannot
    /// be saved is still open in the journal, and a reopened monitor still
    /// restores it closed.
    #[test]
    fn a_retired_agent_ask_whose_save_failed_is_not_approvable_after_restart() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let Admission::Required {
            pending_request_id: ask,
        } = admit_of(&monitor, &binding("ignored"), r#"{"game_id":"game-1"}"#)
        else {
            panic!("the agent call asks");
        };
        let saved = std::fs::read(queue_path(dir.path())).unwrap();
        {
            let _unsealable =
                crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
            monitor.retire_requester_approvals(&[], &[], Some(9));
        }
        assert_eq!(
            std::fs::read(queue_path(dir.path())).unwrap(),
            saved,
            "the retirement was not saved"
        );
        assert!(monitor.approve_pending(&ask, ApprovalChoice::Once).is_err());
        drop(monitor);

        let reopened = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_retired_at_restart(&reopened, &ask);
        assert_eq!(needs_you_decisions(&reopened, "retired:host_restarted"), 1);
    }

    /// Stint 1624: no ask crosses a restart with its approve button, whoever
    /// made it. None of these was retired or answered before the restart.
    #[test]
    fn no_ask_from_a_previous_session_is_approvable() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let agent = pending_of(admit_of(
            &monitor,
            &binding("ignored"),
            r#"{"game_id":"game-1"}"#,
        ));
        let send_args = r#"{"pane_id":42,"text_fingerprint":"hash","operation_id":"op-send"}"#;
        let mut send = binding(&fingerprint_args(send_args).unwrap());
        send.target_type = TargetType::Capability;
        send.target_id = "pane.send".into();
        send.call_id = "pane-send".into();
        let pane_send = pending_of(admit_of(&monitor, &send, send_args));
        let mut connector = binding("ignored");
        connector.actor = crate::broker::principal::Principal::plugin("probe", None).into();
        let plugin_tool = pending_of(admit_of(&monitor, &connector, r#"{"game_id":"game-2"}"#));
        let capability = pending_of(plugin_capability_admit(
            &monitor,
            ws.path(),
            4,
            r#"{"host_scope":"api.example","request":"fp-a"}"#,
        ));
        let cli_operation = pending_of(monitor.admit_cli_operation(
            AdmitRequest {
                call_id: "call-cli",
                tool: "cli.op.mutate",
                input_json: r#"{"cli_operation_id":"task.set","binding":"task.set#bind-1","values":{"priority":"p1"}}"#,
                principal: &crate::broker::principal::Principal::plugin("board", Some(4)),
                actor_scope: ActorScope::User,
                trust_origin: "host",
                workspace_root: ws.path(),
                context_id: 9,
                package_id: "pkg-a",
                instance_id: 4,
                target_type: TargetType::CliOperation,
            },
            &crate::broker::ask::Ask::default(),
        ));
        let asks = [agent, pane_send, plugin_tool, capability, cli_operation];
        drop(monitor);

        let reopened = PermissionMonitor::open_profile(dir.path()).unwrap();
        for ask in &asks {
            assert_retired_at_restart(&reopened, ask);
        }
        assert_eq!(
            needs_you_decisions(&reopened, "retired:host_restarted"),
            asks.len()
        );
    }

    /// Stint 1638: a Once grant is session memory. An Always save that writes
    /// the store while it is unspent does not carry it across a restart.
    #[test]
    fn a_once_grant_does_not_survive_a_restart_after_an_always_save() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let principal = crate::broker::principal::Principal::plugin("board", Some(4));
        let admit = |monitor: &PermissionMonitor, input: &str| {
            monitor.admit_cli_operation(
                AdmitRequest {
                    call_id: "call-cli",
                    tool: "cli.op.mutate",
                    input_json: input,
                    principal: &principal,
                    actor_scope: ActorScope::User,
                    trust_origin: "host",
                    workspace_root: ws.path(),
                    context_id: 9,
                    package_id: "pkg-a",
                    instance_id: 4,
                    target_type: TargetType::CliOperation,
                },
                &crate::broker::ask::Ask::default(),
            )
        };
        let a = r#"{"cli_operation_id":"task.set","binding":"task.set#bind-1","values":{"priority":"p1"}}"#;
        let b = r#"{"cli_operation_id":"task.close","binding":"task.close#bind-2","values":{}}"#;

        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let ask_a = pending_of(admit(&monitor, a));
        monitor
            .approve_pending(&ask_a, ApprovalChoice::Once)
            .unwrap();
        let ask_b = pending_of(admit(&monitor, b));
        monitor
            .approve_pending(&ask_b, ApprovalChoice::Always)
            .unwrap();
        let Admission::Proceed { grant_id, .. } = admit(&monitor, a) else {
            panic!("the Once grant covers A in this session");
        };
        monitor.consume_once(&grant_id, Some("op-a"));
        drop(monitor);

        let reopened = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(
            matches!(admit(&reopened, a), Admission::Required { .. }),
            "a Once approval must not authorize again after a restart"
        );
        assert!(
            matches!(admit(&reopened, b), Admission::Proceed { .. }),
            "an Always grant still persists and matches after a restart"
        );
    }

    /// Stint 1624: a denial whose queue save failed does not come back open.
    #[test]
    fn a_denied_ask_whose_save_failed_is_not_approvable_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let ask = pending_of(admit_of(
            &monitor,
            &binding("ignored"),
            r#"{"game_id":"game-1"}"#,
        ));
        let saved = std::fs::read(queue_path(dir.path())).unwrap();
        let blocker = block_queue_saves(dir.path());
        monitor.approve_pending(&ask, ApprovalChoice::Deny).unwrap();
        assert_eq!(
            std::fs::read(queue_path(dir.path())).unwrap(),
            saved,
            "the denial was not saved"
        );
        std::fs::remove_dir(&blocker).unwrap();
        drop(monitor);

        let reopened = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_retired_at_restart(&reopened, &ask);
    }

    /// Stint 1624: putting back a journal copied while the ask was open
    /// restores no approval.
    #[test]
    fn a_rolled_back_journal_restores_no_approval() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let ask = pending_of(admit_of(
            &monitor,
            &binding("ignored"),
            r#"{"game_id":"game-1"}"#,
        ));
        let copy = std::fs::read(queue_path(dir.path())).unwrap();
        monitor.approve_pending(&ask, ApprovalChoice::Deny).unwrap();
        assert_ne!(std::fs::read(queue_path(dir.path())).unwrap(), copy);
        drop(monitor);
        std::fs::write(queue_path(dir.path()), &copy).unwrap();

        let reopened = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_retired_at_restart(&reopened, &ask);
    }

    /// Stint 1624: a start with a locked Keychain loads no queue; the unlock
    /// restores the question and retires the ask, and the next start has
    /// nothing approvable either.
    #[test]
    fn a_locked_keychain_start_then_unlock_restores_no_approval() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let ask;
        {
            seal_profile_grant(dir.path(), ws.path());
            super::super::integrity::mark_clean_shutdown(dir.path());
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            ask = pending_of(admit_of(
                &monitor,
                &binding("ignored"),
                r#"{"game_id":"game-1"}"#,
            ));
            monitor
                .file_needs_you(NeedsYouFile {
                    kind: NeedsYouKind::Question,
                    actor: crate::broker::principal::RecordOwner::requester(
                        &crate::broker::principal::Principal::agent("agent:test").unwrap(),
                    ),
                    resource: "task-unlock".to_string(),
                    summary: "Keep me across keychain prompt".to_string(),
                    expires_at: None,
                    run_tag: Some("q-unlock".to_string()),
                })
                .unwrap();
            super::super::integrity::mark_clean_shutdown(dir.path());
        }
        {
            let _denied =
                crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            assert!(
                monitor.show_pending(&ask).is_none(),
                "locked: nothing loaded"
            );
            let keychain_id = monitor
                .open_needs_you()
                .into_iter()
                .find(|row| row.kind == NeedsYouKind::Keychain)
                .expect("the Keychain item")
                .id;
            monitor
                .resolve_needs_you_for_test(&keychain_id, true)
                .expect("interactive unlock succeeds");
            let open = monitor.open_needs_you();
            assert!(
                open.iter().any(|row| row.kind == NeedsYouKind::Question),
                "the question is restored: {open:?}"
            );
            assert_retired_at_restart(&monitor, &ask);
            super::super::integrity::mark_clean_shutdown(dir.path());
        }
        let reopened = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(reopened.show_pending(&ask).is_none());
        assert!(reopened
            .approve_pending(&ask, ApprovalChoice::Always)
            .is_err());
    }

    /// Stint 1624: the Keychain reload restores the queue into a live
    /// session; it must not reopen what this session already resolved, nor
    /// touch what this session still holds open.
    #[test]
    fn a_keychain_reload_does_not_reopen_what_this_session_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let (ask, widen) = widen_for_pending_ask(&monitor);
        let blocker = block_queue_saves(dir.path());
        monitor
            .resolve_needs_you_from(&widen, false, ResolveSurface::Desktop)
            .unwrap();
        std::fs::remove_dir(&blocker).unwrap();
        monitor.restore_queue();
        assert_eq!(
            monitor
                .host_records()
                .question(&widen)
                .and_then(|row| row.resolution),
            Some(NeedsYouResolution::Denied)
        );
        assert!(
            monitor.show_pending(&ask).is_some(),
            "this session's own open ask keeps its pending row"
        );
    }

    /// Stint 1624: an agent's widen request and a tool-for-this-run request
    /// change authority when approved, so neither crosses a restart.
    #[test]
    fn no_widen_or_tool_request_from_a_previous_session_is_approvable() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let (_, widen) = widen_for_pending_ask(&monitor);
        let tool_request = monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::PermissionRequest,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:test").unwrap(),
                ),
                resource: "fs.write".to_string(),
                summary: "Allow fs.write for this run".to_string(),
                expires_at: None,
                run_tag: Some("run-1".to_string()),
            })
            .unwrap();
        drop(monitor);

        let reopened = PermissionMonitor::open_profile(dir.path()).unwrap();
        let entries = reopened.list_entries();
        for id in [&widen, &tool_request] {
            assert_eq!(
                reopened
                    .host_records()
                    .question(id)
                    .and_then(|row| row.resolution),
                Some(NeedsYouResolution::Retired),
                "{id}"
            );
            let approve = reopened.resolve_needs_you_from(id, true, ResolveSurface::Desktop);
            assert!(
                !matches!(&approve, Ok(receipt) if !receipt.already),
                "{id}: {approve:?}"
            );
        }
        assert_eq!(
            reopened.list_entries(),
            entries,
            "nothing applied or minted"
        );
        assert_eq!(needs_you_decisions(&reopened, "retired:host_restarted"), 3);
    }

    /// Stint 1489: closing a pane retires its plugin asks.
    #[test]
    fn retiring_a_pane_retires_its_plugin_capability_asks() {
        let monitor = PermissionMonitor::ephemeral();
        let ws = tempfile::tempdir().unwrap();
        let ask = pending_of(plugin_capability_admit(
            &monitor,
            ws.path(),
            4,
            r#"{"host_scope":"api.example","request":"fp-a"}"#,
        ));
        monitor.retire_requester_approvals(&[], &[4], None);
        assert!(monitor.show_pending(&ask).is_none());
        assert_eq!(
            monitor.approval_resolution(&ask),
            Some(ApprovalChoice::Deny)
        );
    }

    #[test]
    fn needs_you_question_and_blocked_run_resolve_without_a_grant() {
        let monitor = PermissionMonitor::ephemeral();
        monitor.set_now_for_test(1_000);
        let question = monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:guide").unwrap(),
                ),
                resource: "repo".into(),
                summary: "Which branch should I push?".into(),
                expires_at: Some(1_050),
                run_tag: Some("run-9".into()),
            })
            .unwrap();
        let blocked = monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::BlockedRun,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:guide").unwrap(),
                ),
                resource: "ci".into(),
                summary: "Runner stopped before the build finished".into(),
                expires_at: None,
                run_tag: Some("run-9".into()),
            })
            .unwrap();
        assert!(monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::ApprovalClick,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:guide").unwrap()
                ),
                resource: "repo".into(),
                summary: "no".into(),
                expires_at: None,
                run_tag: None,
            })
            .is_err());
        let again_blocked = monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::BlockedRun,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:guide").unwrap(),
                ),
                resource: "ci".into(),
                summary: "Runner stopped before the build finished".into(),
                expires_at: None,
                run_tag: Some("run-9".into()),
            })
            .unwrap();
        assert_eq!(again_blocked, blocked);
        assert_eq!(monitor.host_records().questions(true).len(), 2);
        monitor.set_now_for_test(1_050);
        let open = monitor.host_records().questions(true);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, blocked);
        assert_eq!(needs_you_decisions(&monitor, "auto_denied"), 1);
        let grants = monitor.store().records().len();
        let receipt = monitor.resolve_needs_you_for_test(&blocked, true).unwrap();
        assert!(!receipt.already);
        assert_eq!(receipt.resolution, NeedsYouResolution::Approved);
        assert_eq!(monitor.store().records().len(), grants);
        let again = monitor.resolve_needs_you_for_test(&blocked, false).unwrap();
        assert!(again.already);
        assert_eq!(again.resolution, NeedsYouResolution::Approved);
        let denied = monitor.resolve_needs_you_for_test(&question, true).unwrap();
        assert!(denied.already);
        assert_eq!(denied.resolution, NeedsYouResolution::Denied);
        assert_eq!(needs_you_decisions(&monitor, "approved"), 1);
    }

    #[test]
    fn allow_plugin_tool_keeps_identity_and_resource_boundaries() {
        let monitor = PermissionMonitor::ephemeral();
        let row = binding("ignored");
        let first = r#"{"game_id":"game-1","move":"e2e4"}"#;
        let next = r#"{"game_id":"game-1","move":"d2d4"}"#;
        let Admission::Required { pending_request_id } = admit_of(&monitor, &row, first) else {
            panic!("first call must ask");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::AllowTool)
            .unwrap();
        assert!(
            matches!(admit_of(&monitor, &row, next), Admission::Proceed { .. }),
            "explicit tool consent must cover changed arguments"
        );
        for changed in 0..5 {
            let mut other = row.clone();
            match changed {
                0 => {
                    other.actor = crate::broker::principal::Principal::agent("agent:other")
                        .unwrap()
                        .into()
                }
                1 => other.context_id = Some(10),
                2 => other.instance_id = Some(5),
                3 => other.package_id = "other-package".into(),
                _ => other.workspace_root = PathBuf::from("/other"),
            }
            assert!(matches!(
                admit_of(&monitor, &other, next),
                Admission::Required { .. }
            ));
        }
        assert!(matches!(
            admit_of(&monitor, &row, r#"{"game_id":"game-2","move":"d2d4"}"#),
            Admission::Required { .. }
        ));
        let grant = monitor
            .store()
            .records()
            .iter()
            .find(|r| r.decision == Decision::Allow)
            .unwrap()
            .clone();
        assert!(
            !grant.tool_scoped,
            "legacy broad tool scope skips identity checks"
        );
        assert!(grant.args_unbound);
        let mut next_binding = row.clone();
        next_binding.args_fingerprint = fingerprint_args(next).unwrap();
        next_binding.session_id = Some(monitor.session_id().to_string());
        let request = PermissionRequest::exact(&next_binding);
        assert!(grant.matches(&request, grant.created_at));
        next_binding.session_id = Some("restarted-host".into());
        assert!(!grant.matches(&PermissionRequest::exact(&next_binding), grant.created_at));
        assert_eq!(grant.duration, GrantDuration::Session);
        let caller = PermissionCaller {
            revoke_scope: crate::broker::gate::RevokeScope::Own,
            owner: row.actor.owner(),
        };
        assert!(matches!(
            monitor.mutate_entry(&grant.grant_id, "revoke", &caller),
            PermissionMutation::Applied { .. }
        ));
        assert!(matches!(
            admit_of(&monitor, &row, next),
            Admission::Required { .. }
        ));
    }

    #[test]
    fn approval_single_decision_rejects_repeated_and_concurrent_answers() {
        let monitor = std::sync::Arc::new(PermissionMonitor::ephemeral());
        let Admission::Required { pending_request_id } =
            admit_of(&monitor, &binding("ignored"), "{}")
        else {
            panic!("requires approval");
        };
        let results = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        monitor.approve_pending(&pending_request_id, ApprovalChoice::Once)
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Deny)
            .is_err());
        assert!(monitor.list_pending().is_empty());
    }

    #[test]
    fn approval_summary_names_action_for_empty_arguments() {
        let monitor = PermissionMonitor::ephemeral();
        let row = binding("ignored");
        admit_of(&monitor, &row, "{}");
        let entries = monitor.host_records().questions(true);
        assert!(entries[0].summary.contains("chess.play"));
        assert_ne!(entries[0].summary, "{}");
    }

    /// The prompt shows the duration asked for and the click applies exactly it.
    #[test]
    fn a_filed_session_request_shows_and_applies_session() {
        let monitor = PermissionMonitor::ephemeral();
        let row = binding("ignored");
        let args = r#"{"game_id":"game-1","move":"e2e4"}"#;
        let Admission::Required { pending_request_id } = admit_of(&monitor, &row, args) else {
            panic!("first call asks");
        };
        let PermissionMutation::NeedsYou { needs_you_id, .. } = monitor.mutate_entry_for(
            &pending_request_id,
            "allow",
            &agent_caller(),
            Some(ApprovalChoice::Session),
        ) else {
            panic!("a request files a widen item");
        };
        let item = monitor.needs_you_of(&needs_you_id).unwrap();
        assert!(item.summary.contains("allow (this session)"), "{}", item.summary);
        monitor.resolve_needs_you_for_test(&needs_you_id, true).unwrap();
        let granted = monitor.store().records().to_vec();
        assert!(
            granted
                .iter()
                .any(|r| r.decision == Decision::Allow && r.duration == GrantDuration::Session),
            "{granted:?}"
        );
        assert!(!granted.iter().any(|r| r.duration == GrantDuration::Always));
    }

    /// With nothing asked, a pending ask applies one use, never a standing row.
    #[test]
    fn a_filed_pending_allow_defaults_to_once() {
        let monitor = PermissionMonitor::ephemeral();
        let row = binding("ignored");
        let args = r#"{"game_id":"game-1","move":"e2e4"}"#;
        let Admission::Required { pending_request_id } = admit_of(&monitor, &row, args) else {
            panic!("first call asks");
        };
        let PermissionMutation::NeedsYou { needs_you_id, .. } =
            monitor.mutate_entry(&pending_request_id, "allow", &agent_caller())
        else {
            panic!("a request files a widen item");
        };
        assert!(monitor
            .needs_you_of(&needs_you_id)
            .unwrap()
            .summary
            .contains("allow (once)"));
        monitor.resolve_needs_you_for_test(&needs_you_id, true).unwrap();
        assert!(!monitor
            .store()
            .records()
            .iter()
            .any(|r| r.duration == GrantDuration::Always));
    }

    #[test]
    fn deny_once_asks_again_and_always_deny_sticks_until_reset() {
        let monitor = PermissionMonitor::ephemeral();
        let args = r#"{"game_id":"game-1","move":"e2e4"}"#;
        let row = binding("ignored");
        let Admission::Required { pending_request_id } = admit_of(&monitor, &row, args) else {
            panic!("first call asks");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Deny)
            .unwrap();
        assert!(
            monitor
                .list_entries()
                .iter()
                .all(|entry| entry.kind != "deny"),
            "a single deny stores nothing"
        );
        let Admission::Required { pending_request_id } = admit_of(&monitor, &row, args) else {
            panic!("deny once asks again");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::DenyAlways)
            .unwrap();
        let deny_id = monitor
            .list_entries()
            .into_iter()
            .find(|entry| entry.kind == "deny")
            .expect("always deny is listed")
            .id;
        assert!(
            matches!(admit_of(&monitor, &row, args), Admission::Denied { .. }),
            "always deny answers the next call"
        );
        let agent = PermissionCaller {
            revoke_scope: crate::broker::gate::RevokeScope::Own,
            owner: crate::broker::principal::RecordOwner::stored(
                crate::broker::ActorType::Agent,
                "agent:test",
            ),
        };
        let filed = monitor.mutate_entry(&deny_id, "allow", &agent);
        assert!(
            matches!(filed, PermissionMutation::NeedsYou { .. }),
            "an agent cannot allow itself: {filed:?}"
        );
        assert!(monitor
            .list_entries()
            .iter()
            .any(|entry| entry.id == deny_id));
        // What the desktop click applies once the request is approved.
        let reset = monitor.apply_mutation_for_test(&deny_id, "reset");
        assert!(
            matches!(reset, PermissionMutation::Applied { .. }),
            "{reset:?}"
        );
        assert!(
            matches!(admit_of(&monitor, &row, args), Admission::Required { .. }),
            "reset asks again"
        );
        let Admission::Required { pending_request_id } = admit_of(&monitor, &row, args) else {
            panic!("pending after reset");
        };
        // The previous required admission is still pending; approving always
        // on it creates the grant the revoke case removes.
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Always)
            .unwrap();
        let grant_id = monitor
            .list_entries()
            .into_iter()
            .find(|entry| entry.kind == "allow")
            .expect("persistent grant is listed")
            .id;
        assert!(matches!(
            admit_of(&monitor, &row, args),
            Admission::Proceed { .. }
        ));
        let foreign = monitor.mutate_entry(&grant_id, "revoke", &agent);
        assert!(
            matches!(foreign, PermissionMutation::NeedsYou { .. }),
            "another principal's row is not revoked directly: {foreign:?}"
        );
        assert!(
            matches!(admit_of(&monitor, &row, args), Admission::Proceed { .. }),
            "a filed revoke changes nothing yet"
        );
        let owner = PermissionCaller {
            revoke_scope: crate::broker::gate::RevokeScope::Own,
            owner: row.actor.owner(),
        };
        let revoked = monitor.mutate_entry(&grant_id, "revoke", &owner);
        assert!(
            matches!(revoked, PermissionMutation::Applied { .. }),
            "{revoked:?}"
        );
        assert!(
            matches!(admit_of(&monitor, &row, args), Admission::Required { .. }),
            "revoke asks again"
        );
        let denied = structured_error("permission_denied", "call-1", None);
        assert!(denied.contains("plexi permissions list"), "{denied}");
        assert!(denied.contains("plexi permissions reset"), "{denied}");
        assert!(!denied.contains("gear"), "{denied}");
    }

    #[test]
    fn hand_edited_grant_file_does_not_grant() {
        let victim = tempfile::tempdir().unwrap();
        let donor = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let mut donor_store = GrantStore::load_or_default(donor.path()).unwrap();
        donor_store.record(GrantRecord::plugin_capability(
            "my-app",
            ws.path(),
            crate::app::permissions::Capability::NetHttp,
            Decision::Allow,
        ));
        donor_store.save();
        let mut empty = GrantStore::load_or_default(victim.path()).unwrap();
        empty.save();
        let signed = std::fs::read_to_string(donor.path().join("grants.toml")).unwrap();
        let sealed_empty = std::fs::read_to_string(victim.path().join("grants.toml")).unwrap();
        let body = signed
            .lines()
            .filter(|line| !line.starts_with("# plexi-mac:"))
            .collect::<Vec<_>>()
            .join("\n");
        let mac = sealed_empty
            .lines()
            .find(|line| line.starts_with("# plexi-mac:"))
            .expect("empty file is sealed");
        let forged = format!("{body}\n{mac}\n");
        assert!(
            forged.contains("allow"),
            "the forged file must actually add a grant: {forged}"
        );
        std::fs::write(victim.path().join("grants.toml"), &forged).unwrap();

        // A startup loader can quarantine the file before any monitor exists.
        // The later monitor must still fail closed and file Needs you.
        let preloaded = GrantStore::load_or_default(victim.path()).unwrap();
        assert!(preloaded.records().is_empty());
        assert!(
            !victim.path().join("grants.toml").exists(),
            "the startup load quarantines a forged grants file"
        );
        let monitor = PermissionMonitor::open_profile(victim.path()).unwrap();
        assert!(monitor.store().records().is_empty());
        let req = PermissionRequest::plugin_capability(
            "my-app",
            ws.path(),
            crate::app::permissions::Capability::NetHttp,
        );
        assert_eq!(monitor.store().evaluate(&req, None), Decision::Ask);
        let alerts = monitor.open_needs_you();
        assert!(
            alerts.iter().any(|row| row.kind == NeedsYouKind::Integrity),
            "{alerts:?}"
        );
        assert!(
            !victim.path().join("grants.toml").exists(),
            "a forged grants file is quarantined"
        );
    }

    #[test]
    fn edited_and_deleted_audit_lines_are_detected() {
        let edited = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(edited.path()).unwrap();
        monitor.note_denial(
            &crate::broker::principal::RecordOwner::stored(
                crate::broker::ActorType::Agent,
                "actor",
            ),
            "c1",
            "res",
            "op",
            "denied",
        );
        monitor.note_denial(
            &crate::broker::principal::RecordOwner::stored(
                crate::broker::ActorType::Agent,
                "actor",
            ),
            "c2",
            "res",
            "op",
            "denied",
        );
        drop(monitor);
        let path = edited.path().join("permission-audit.jsonl");
        let original = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<String> = original.lines().map(str::to_string).collect();
        assert!(lines.len() >= 2, "{original}");
        lines[0] = lines[0].replace("denied", "allowed");
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        let err = crate::broker::seal::verify_audit(TEST_HOST, &path)
            .expect_err("an edited line must fail");
        assert!(err.contains("mac"), "{err}");
        let monitor = PermissionMonitor::open_profile(edited.path()).unwrap();
        assert!(
            monitor
                .open_needs_you()
                .iter()
                .any(|row| row.kind == NeedsYouKind::Integrity),
            "an edited audit line files needs you"
        );

        let deleted = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(deleted.path()).unwrap();
        monitor.note_denial(
            &crate::broker::principal::RecordOwner::stored(
                crate::broker::ActorType::Agent,
                "actor",
            ),
            "c1",
            "res",
            "op",
            "denied",
        );
        monitor.note_denial(
            &crate::broker::principal::RecordOwner::stored(
                crate::broker::ActorType::Agent,
                "actor",
            ),
            "c2",
            "res",
            "op",
            "denied",
        );
        drop(monitor);
        let path = deleted.path().join("permission-audit.jsonl");
        let original = std::fs::read_to_string(&path).unwrap();
        let first = original.lines().next().expect("first audit line");
        std::fs::write(&path, format!("{first}\n")).unwrap();
        let err = crate::broker::seal::verify_audit(TEST_HOST, &path)
            .expect_err("a deleted line must fail");
        assert!(err.contains("tip"), "{err}");
        std::fs::remove_file(&path).unwrap();
        let err = crate::broker::seal::verify_audit(TEST_HOST, &path)
            .expect_err("a deleted log must fail");
        assert!(err.contains("deleted"), "{err}");

        let monitor = PermissionMonitor::open_profile(deleted.path()).unwrap();
        assert!(
            monitor
                .open_needs_you()
                .iter()
                .any(|row| row.kind == NeedsYouKind::Integrity),
            "a deleted audit log files needs you"
        );
    }

    #[test]
    fn a_restart_keeps_a_blocked_run_and_retires_the_approval() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(dir.path()).unwrap();
        let args = r#"{"game_id":"game-1","move":"e2e4","expected_revision":0,"operation_id":"op-persist"}"#;
        let mut base = binding(&fingerprint_args(args).unwrap());
        base.session_id = Some(monitor.session_id().to_string());
        let Admission::Required { pending_request_id } = admit_of(&monitor, &base, args) else {
            panic!("a click approval must be filed");
        };
        let blocked = monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::BlockedRun,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:guide").unwrap(),
                ),
                resource: "ci".into(),
                summary: "Runner stopped".into(),
                expires_at: None,
                run_tag: Some("run-persist".into()),
            })
            .unwrap();
        drop(monitor);
        let restored = PermissionMonitor::reload_for_test(dir.path());
        let open = restored.host_records().questions(true);
        assert!(open.iter().any(|row| row.id == blocked), "{open:?}");
        // Stint 1624: the approval does not cross the restart; its exact
        // request asks again.
        assert!(
            open.iter().all(|row| row.id != pending_request_id),
            "{open:?}"
        );
        assert_retired_at_restart(&restored, &pending_request_id);
        assert!(
            restored
                .resolve_needs_you_for_test(&pending_request_id, true)
                .unwrap()
                .already
        );
        let mut retry = base.clone();
        retry.session_id = Some(restored.session_id().to_string());
        assert!(
            matches!(
                admit_of(&restored, &retry, args),
                Admission::Required { .. }
            ),
            "the exact request asks again"
        );
        let question = restored.resolve_needs_you_for_test(&blocked, true).unwrap();
        assert_eq!(question.run_outcome, RunOutcome::OutcomeUnknown);
    }

    #[test]
    fn forged_queue_is_not_a_grant_and_is_not_silent() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(dir.path()).unwrap();
        let args =
            r#"{"game_id":"game-1","move":"e2e4","expected_revision":0,"operation_id":"op-forge"}"#;
        let mut base = binding(&fingerprint_args(args).unwrap());
        base.session_id = Some(monitor.session_id().to_string());
        let Admission::Required { pending_request_id } = admit_of(&monitor, &base, args) else {
            panic!("a click approval must be filed");
        };
        drop(monitor);
        let journal = dir.path().join("host").join("needs-you.json");
        std::fs::write(
            &journal,
            b"{\"schema\":1,\"items\":[{\"id\":\"req_forged\",\"kind\":\"approval_click\",\"resolution\":\"approved\"}]}\n#mac 00\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("needs-you.json"),
            b"{\"id\":\"req_planted\",\"resolution\":\"approved\"}\n",
        )
        .unwrap();
        let restored = PermissionMonitor::reload_for_test(dir.path());
        let open = restored.host_records().questions(true);
        assert!(
            open.iter()
                .all(|row| row.id != "req_forged" && row.id != "req_planted"),
            "forged ids must not be listed: {open:?}"
        );
        assert!(
            open.iter().any(|row| row.kind == NeedsYouKind::Integrity),
            "a rejected queue must surface an integrity item, not disappear: {open:?}"
        );
        assert!(restored.resolve_needs_you_for_test("req_forged", true).is_err());
        assert!(
            restored
                .store()
                .records()
                .iter()
                .all(|record| record.grant_id != "req_forged"),
            "a forged file must not become a grant"
        );
        assert_ne!(pending_request_id, "req_forged");
        let _ = pending_request_id;
    }

    #[test]
    fn deleted_queue_is_an_integrity_item() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(dir.path()).unwrap();
        let args = r#"{"game_id":"game-1","move":"e2e4","expected_revision":0,"operation_id":"op-delete"}"#;
        let mut base = binding(&fingerprint_args(args).unwrap());
        base.session_id = Some(monitor.session_id().to_string());
        let Admission::Required { .. } = admit_of(&monitor, &base, args) else {
            panic!("a click approval must be filed");
        };
        drop(monitor);
        std::fs::remove_file(dir.path().join("host").join("needs-you.json")).unwrap();
        let restored = PermissionMonitor::reload_for_test(dir.path());
        let open = restored.host_records().questions(true);
        assert!(
            open.iter().any(|row| row.kind == NeedsYouKind::Integrity),
            "deleting the queue must be reported: {open:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn host_queue_directory_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(dir.path()).unwrap();
        let args =
            r#"{"game_id":"game-1","move":"e2e4","expected_revision":0,"operation_id":"op-mode"}"#;
        let mut base = binding(&fingerprint_args(args).unwrap());
        base.session_id = Some(monitor.session_id().to_string());
        let Admission::Required { .. } = admit_of(&monitor, &base, args) else {
            panic!("a click approval must be filed");
        };
        let host = dir.path().join("host");
        let dir_mode = std::fs::metadata(&host).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(host.join("needs-you.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "host directory must be mode 0700");
        assert_eq!(file_mode, 0o600);
        assert!(
            !host.join("seal.key").exists(),
            "the journal key lives in the host seal store"
        );
        let journal = std::fs::read(host.join("needs-you.json")).unwrap();
        let key = super::super::seal::existing_mac_key(TEST_HOST, dir.path())
            .unwrap()
            .unwrap();
        assert!(!journal
            .windows(key.len())
            .any(|window| window == key.as_slice()));
        assert!(!dir.path().join("needs-you.json").exists());
        assert!(!dir.path().join("secrets.json").exists());
    }

    fn needs_you_decisions(monitor: &PermissionMonitor, decision: &str) -> usize {
        monitor
            .audit_records()
            .iter()
            .filter(|fact| fact.kind == "needs_you" && fact.decision == decision)
            .count()
    }
    #[test]
    fn client_resolve_is_refused_and_leaves_the_pending() {
        let monitor = PermissionMonitor::ephemeral();
        let args = r#"{"game_id":"game-1","move":"e2e4","expected_revision":0,"operation_id":"op-refuse"}"#;
        let fp = fingerprint_args(args).unwrap();
        let mut row = binding(&fp);
        row.session_id = Some(monitor.session_id().to_string());
        let id = match admit_of(&monitor, &row, args) {
            Admission::Required { pending_request_id } => pending_request_id,
            Admission::Proceed { .. } => panic!("expected a pending ask, grant matched"),
            Admission::Denied { code } => panic!("expected a pending ask, denied {code}"),
        };
        monitor.refuse_client_resolve(&id);
        assert!(monitor.show_pending(&id).is_some(), "the pending stays");
        let audit = monitor.audit_records();
        assert!(
            audit.iter().any(|fact| {
                fact.kind == "refuse" && fact.decision == "refused_resolve" && fact.call_id == id
            }),
            "refuse row missing: {audit:?}"
        );
        assert!(
            monitor.approve_pending(&id, ApprovalChoice::Once).is_ok(),
            "the desktop path can still approve"
        );
    }

    /// First launch may encounter the files either before or just after
    /// provisioning the profile key. Neither case authenticates a decision.
    fn with_first_load_profiles(check: impl Fn(&Path)) {
        crate::broker::host_key::without_mac_key(|| {
            let new_profile = tempfile::tempdir().unwrap();
            check(new_profile.path());

            let keyed_profile = tempfile::tempdir().unwrap();
            crate::broker::seal::mac_key_bytes(TEST_HOST, keyed_profile.path()).unwrap();
            check(keyed_profile.path());
        });
    }

    #[test]
    fn anchors_unsigned_grants_are_quarantined_on_first_load() {
        with_first_load_profiles(|dir| {
            write_legacy_grants(
                dir,
                vec![GrantRecord::plugin_capability(
                    "sample",
                    dir,
                    crate::app::permissions::Capability::FsRead,
                    Decision::Allow,
                )],
            );
            let store = GrantStore::load_or_default(dir).unwrap();
            assert!(store.records().is_empty());
            assert_eq!(store.integrity_faults()[0].reason, "missing mac");
            let monitor = PermissionMonitor::open_profile(dir).unwrap();
            assert_grants_quarantined(dir, &monitor);
        });
    }

    #[test]
    fn persistence_timed_out_click_commits_on_restart() {
        let _keychain = crate::broker::host_key::ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        seal_profile_grant(profile.path(), workspace.path());
        let monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
        let input = r#"{"host_scope":"api.example","request":"late"}"#;
        let pending = pending_of(plugin_capability_admit(&monitor, workspace.path(), 4, input));
        let grants = profile.path().join("grants.toml");
        let before = std::fs::read(&grants).unwrap();

        let blocked = crate::broker::host_key::BlockingKeychain::add();
        let error = monitor
            .approve_pending(&pending, ApprovalChoice::Always)
            .unwrap_err();
        assert!(
            error.contains(crate::broker::seal::RESTART_TO_RECONCILE),
            "{error}"
        );
        assert_eq!(std::fs::read(&grants).unwrap(), before);
        assert!(!monitor.approval_granted(&pending));
        pending_of(plugin_capability_admit(&monitor, workspace.path(), 4, input));
        drop(blocked); // The abandoned add_new now completes in the mock.
        crate::broker::integrity::mark_clean_shutdown(profile.path());
        drop(monitor);

        let reopened = PermissionMonitor::open_profile(profile.path()).unwrap();
        assert!(matches!(
            plugin_capability_admit(&reopened, workspace.path(), 4, input),
            Admission::Proceed { .. }
        ));
        assert_ne!(std::fs::read(&grants).unwrap(), before);
        assert_no_untrusted(profile.path());
    }

    #[test]
    fn persistence_older_sealed_file_restored_asks() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        seal_profile_grant(profile.path(), workspace.path());
        let grants = profile.path().join("grants.toml");
        let saved = std::fs::read(&grants).unwrap();
        let before = PermissionMonitor::open_profile(profile.path()).unwrap();
        let id = before.store().records()[0].grant_id.clone();
        assert!(before.revoke_grant_id(&id).unwrap());
        crate::broker::integrity::mark_clean_shutdown(profile.path());
        drop(before);
        std::fs::write(grants, saved).unwrap();
        assert_persistence_refusal(profile.path(), workspace.path());
    }

    #[test]
    fn persistence_stamp_removed_with_older_sealed_file_asks() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        seal_profile_grant(profile.path(), workspace.path());
        let grants = profile.path().join("grants.toml");
        let saved = std::fs::read(&grants).unwrap();
        let before = PermissionMonitor::open_profile(profile.path()).unwrap();
        let id = before.store().records()[0].grant_id.clone();
        assert!(before.revoke_grant_id(&id).unwrap());
        drop(before);
        std::fs::write(grants, saved).unwrap();
        std::fs::remove_file(profile.path().join("permission-integrity.toml")).unwrap();
        assert_persistence_refusal(profile.path(), workspace.path());
    }

    fn assert_persistence_refusal(profile: &Path, workspace: &Path) {
        let request = PermissionRequest::plugin_capability(
            "my-app",
            workspace,
            crate::app::permissions::Capability::NetHttp,
        );
        let reopened = PermissionMonitor::open_profile(profile).unwrap();
        assert_eq!(reopened.store().evaluate(&request, None), Decision::Ask);
        assert_grants_quarantined(profile, &reopened);
    }

    /// An unsigned `permissions.toml` is never adopted (stint 1288); since
    /// stint 1238 slice 5 no `permissions.toml` is read at all, and it is
    /// moved to an inert name.
    #[test]
    fn anchors_unsigned_permissions_are_retired_unread_on_first_load() {
        with_first_load_profiles(|dir| {
            write_legacy_permissions(dir, dir);
            let monitor = PermissionMonitor::open_profile(dir).unwrap();
            assert!(monitor.store().records().is_empty());
            assert_eq!(monitor.capability_decision("sample", "", dir, "fs.write"), None);
            assert!(!dir.join("permissions.toml").exists());
            assert!(dir_names(dir)
                .iter()
                .any(|name| name.starts_with("permissions.toml.retired-")));
        });
    }

    #[test]
    fn anchors_unsigned_audit_is_quarantined_on_first_open() {
        crate::broker::host_key::without_mac_key(|| {
            let dir = tempfile::tempdir().unwrap();
            let file = "permission-audit.jsonl";
            let original = b"{\"kind\":\"grant\",\"decision\":\"allow\"}\n";
            std::fs::write(dir.path().join(file), original).unwrap();
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            assert!(integrity_resources(&monitor).contains(&file.to_owned()));
            let quarantine = dir_names(dir.path())
                .into_iter()
                .find(|name| name.starts_with("permission-audit.jsonl.untrusted-"))
                .unwrap();
            assert_eq!(
                std::fs::read(dir.path().join(quarantine)).unwrap(),
                original
            );
        });
    }

    #[test]
    fn anchors_unsigned_plugin_admissions_and_capabilities_are_refused() {
        crate::broker::host_key::without_mac_key(|| {
            let dir = tempfile::tempdir().unwrap();
            let ws = tempfile::tempdir().unwrap();
            let admission = |tool: &str, actor_type: ActorType, actor_id: &str| {
                let binding = ExactBinding {
                    agent_run: None,
                    actor: crate::broker::principal::Principal::from_actor(
                        actor_type, actor_id, None,
                    )
                    .unwrap()
                    .into(),
                    actor_scope: ActorScope::User,
                    trust_origin: "host".to_string(),
                    workspace_root: ws.path().to_path_buf(),
                    target_type: TargetType::Package,
                    target_id: tool.to_string(),
                    resource_scope: super::super::ResourceScope::Workspace,
                    resource_id: None,
                    args_fingerprint: fingerprint_args("{}").unwrap(),
                    session_id: None,
                    package_id: String::new(),
                    instance_id: None,
                    context_id: None,
                    call_id: String::new(),
                    operation_id: String::new(),
                };
                GrantRecord::from_binding(
                    &binding,
                    Decision::Allow,
                    GrantDuration::PackageIdentity,
                    GrantSource::User,
                    &format!("grant_{tool}"),
                )
            };
            write_legacy_grants(
                dir.path(),
                vec![
                    GrantRecord::plugin_capability(
                        "assistant",
                        ws.path(),
                        crate::app::permissions::Capability::FsRead,
                        Decision::Allow,
                    ),
                    admission(
                        crate::host::plugin_admission::LOAD_INSTALLED_TOOL,
                        ActorType::Plugin,
                        "planted",
                    ),
                    admission(
                        crate::host::plugin_admission::TRUST_FOLDER_TOOL,
                        ActorType::User,
                        crate::broker::principal::LOCAL_USER_ID,
                    ),
                ],
            );
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            assert!(monitor.store().records().is_empty());
            assert_grants_quarantined(dir.path(), &monitor);
        });
    }

    #[test]
    fn sealed_profile_rejects_stripped_or_corrupt_mac() {
        let stripped = tempfile::tempdir().unwrap();
        seal_one_grant(stripped.path());
        strip_mac(&stripped.path().join("grants.toml"));
        let monitor = PermissionMonitor::open_profile(stripped.path()).unwrap();
        assert!(monitor.store().records().is_empty());
        assert_grants_quarantined(stripped.path(), &monitor);
        assert_eq!(
            sorted_integrity_resources(&monitor),
            vec!["grants.toml".to_string(), "permission-profile".to_string()]
        );

        let corrupt = tempfile::tempdir().unwrap();
        seal_one_grant(corrupt.path());
        corrupt_mac(&corrupt.path().join("grants.toml"));
        let monitor = PermissionMonitor::open_profile(corrupt.path()).unwrap();
        assert!(monitor.store().records().is_empty());
        assert_grants_quarantined(corrupt.path(), &monitor);
        let resources = sorted_integrity_resources(&monitor);
        assert_eq!(
            resources,
            vec!["grants.toml".to_string(), "permission-profile".to_string()]
        );
        assert!(
            monitor
                .open_needs_you()
                .iter()
                .any(|row| row.summary.contains("bad mac")),
            "{:?}",
            monitor.open_needs_you()
        );

        crate::broker::host_key::without_mac_key(|| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("grants.toml"),
                "records = []\n# plexi-mac:00\n",
            )
            .unwrap();
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            assert!(
                monitor.store().records().is_empty(),
                "a mac line is not a pre-seal file"
            );
            assert_grants_quarantined(dir.path(), &monitor);
        });
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn fresh_profile_with_unreadable_existing_key_offers_recovery() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let original = crate::broker::seal::mac_key_bytes(TEST_HOST, dir.path()).unwrap();
        let _denied = crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let recovery = monitor
            .open_needs_you()
            .into_iter()
            .find(|row| row.kind == NeedsYouKind::Keychain)
            .expect(
                "an unreadable existing key must offer recovery even without profile seal files",
            );
        monitor.resolve_needs_you_for_test(&recovery.id, true).unwrap();
        assert_eq!(
            *crate::broker::seal::mac_key_bytes(TEST_HOST, dir.path()).unwrap(),
            *original
        );
        super::super::integrity::mark_clean_shutdown(dir.path());
        crate::broker::host_key::clear_session_mac();
        let restarted = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(restarted.open_needs_you().is_empty());
        assert_eq!(
            *crate::broker::seal::mac_key_bytes(TEST_HOST, dir.path()).unwrap(),
            *original
        );
        crate::broker::seal::verify_audit(TEST_HOST, &dir.path().join("permission-audit.jsonl"))
            .unwrap();
    }

    #[test]
    fn unreadable_mac_key_rotates_resets_unverified_grants_and_loads_them() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let denied = crate::broker::host_key::UnreadableMacKey::acquire();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_eq!(
            denied.interactive_reads(),
            0,
            "startup must not prompt for the keychain"
        );
        assert!(
            dir.path().join("grants.toml").is_file(),
            "rotation reseals grants.toml instead of quarantining it: {:?}",
            dir_names(dir.path())
        );
        assert!(
            dir.path().join("grants.toml.before-key-rotation").is_file(),
            "the unverified grant file is kept aside"
        );
        assert!(dir.path().join("permission-audit.jsonl").is_file());
        assert_no_untrusted(dir.path());
        assert!(
            monitor.store().records().is_empty(),
            "unverified grants start empty and loaded"
        );
        let req = PermissionRequest::plugin_capability(
            "my-app",
            ws.path(),
            crate::app::permissions::Capability::NetHttp,
        );
        assert_eq!(monitor.store().evaluate(&req, None), Decision::Ask);
        assert!(
            monitor.open_needs_you().iter().all(
                |row| row.kind != NeedsYouKind::Keychain && row.kind != NeedsYouKind::Integrity
            ),
            "a rotated key is not a stuck needs-you item: {:?}",
            monitor.open_needs_you()
        );
        crate::broker::seal::verify_audit(TEST_HOST, &dir.path().join("permission-audit.jsonl"))
            .expect("the reset audit verifies under the new key");
        let saved = GrantStore::load_or_default(dir.path()).unwrap();
        assert!(saved.integrity_faults().is_empty());
        assert!(saved.records().is_empty());
    }

    #[test]
    fn keychain_needs_you_click_rereads_with_interaction_and_loads_grants() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let denied = crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let id = monitor.open_needs_you()[0].id.clone();
        assert_eq!(monitor.open_needs_you()[0].kind, NeedsYouKind::Keychain);
        assert_eq!(denied.interactive_reads(), 0);
        monitor.resolve_needs_you_for_test(&id, true).expect("click unlocks");
        assert_eq!(
            denied.interactive_reads(),
            1,
            "the click reads the key with interaction allowed"
        );
        assert!(
            monitor.open_needs_you().is_empty(),
            "{:?}",
            monitor.open_needs_you()
        );
        assert!(dir.path().join("grants.toml").is_file());
        assert_no_untrusted(dir.path());
        let req = PermissionRequest::plugin_capability(
            "my-app",
            ws.path(),
            crate::app::permissions::Capability::NetHttp,
        );
        assert_eq!(monitor.store().evaluate(&req, None), Decision::Allow);
        crate::broker::seal::verify_audit(TEST_HOST, &dir.path().join("permission-audit.jsonl"))
            .expect("audit still verifies after the key is readable");
    }

    #[test]
    fn keychain_needs_you_click_rotates_when_the_old_key_stays_unreadable() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let denied = crate::broker::host_key::UnreadableMacKey::acquire()
            .delete_needs_prompt()
            .interactive_also_denied();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_eq!(monitor.open_needs_you().len(), 1);
        assert_eq!(monitor.open_needs_you()[0].kind, NeedsYouKind::Keychain);
        assert_eq!(monitor.open_needs_you()[0].summary, KEYCHAIN_ACCESS_SUMMARY);
        let id = monitor.open_needs_you()[0].id.clone();
        monitor.resolve_needs_you_for_test(&id, true).expect("click rotates");
        assert_eq!(
            denied.interactive_reads(),
            0,
            "the old secret stays unreadable"
        );
        assert!(
            monitor.open_needs_you().is_empty(),
            "{:?}",
            monitor.open_needs_you()
        );
        assert!(monitor.store().records().is_empty());
        assert_no_untrusted(dir.path());
        crate::broker::seal::verify_audit(TEST_HOST, &dir.path().join("permission-audit.jsonl"))
            .expect("rotated profile verifies");
        let req = PermissionRequest::plugin_capability(
            "my-app",
            ws.path(),
            crate::app::permissions::Capability::NetHttp,
        );
        assert_eq!(monitor.store().evaluate(&req, None), Decision::Ask);
    }

    #[test]
    fn denying_keychain_needs_you_does_not_prompt_or_load_grants() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let denied = crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let id = monitor.open_needs_you()[0].id.clone();
        monitor
            .resolve_needs_you_for_test(&id, false)
            .expect("deny dismisses");
        assert_eq!(denied.interactive_reads(), 0);
        assert!(monitor.store().records().is_empty());
        assert!(
            monitor.open_needs_you().is_empty(),
            "{:?}",
            monitor.open_needs_you()
        );
        assert!(dir.path().join("grants.toml").is_file());
        assert_no_untrusted(dir.path());
    }

    /// Blocked scenario two (stint 1288): the Keychain item stays open
    /// because its close could not be audited; a revoke the disk missed is
    /// not given back when the item is resolved again, and is sealed then.
    #[test]
    fn a_second_keychain_reload_does_not_give_back_a_revoked_allow() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let _denied = crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let id = monitor.open_needs_you()[0].id.clone();
        monitor.fail_audit(true);
        assert!(monitor.resolve_needs_you_for_test(&id, true).is_err());
        assert!(monitor.open_needs_you().iter().any(|row| row.id == id));
        let req = PermissionRequest::plugin_capability(
            "my-app",
            ws.path(),
            crate::app::permissions::Capability::NetHttp,
        );
        assert_eq!(monitor.store().evaluate(&req, None), Decision::Allow);
        let grant = monitor
            .store()
            .records()
            .iter()
            .find(|row| row.decision == Decision::Allow)
            .expect("the sealed allow loaded")
            .grant_id
            .clone();
        let grants = dir.path().join("grants.toml");
        let sealed = std::fs::read(&grants).unwrap();
        std::fs::remove_file(&grants).unwrap();
        std::fs::create_dir(&grants).unwrap();
        assert!(monitor.revoke_grant_id(&grant).is_err());
        std::fs::remove_dir(&grants).unwrap();
        std::fs::write(&grants, sealed).unwrap();

        monitor.fail_audit(false);
        monitor.resolve_needs_you_for_test(&id, true).unwrap();
        assert_eq!(monitor.store().evaluate(&req, None), Decision::Ask);
        assert!(GrantStore::load_or_default(dir.path())
            .unwrap()
            .records()
            .iter()
            .all(|row| row.grant_id != grant));
    }

    #[test]
    fn unreadable_key_then_bad_mac_quarantines_only_after_the_key_is_read() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let _denied = crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(
            dir.path().join("grants.toml").is_file(),
            "unreadable startup leaves the sealed file in place: {:?}",
            dir_names(dir.path())
        );
        corrupt_mac(&dir.path().join("grants.toml"));
        let id = monitor.open_needs_you()[0].id.clone();
        monitor
            .resolve_needs_you_for_test(&id, true)
            .expect("click reads the key");
        assert_grants_quarantined(dir.path(), &monitor);
        assert!(
            monitor
                .open_needs_you()
                .iter()
                .all(|row| row.kind != NeedsYouKind::Keychain),
            "{:?}",
            monitor.open_needs_you()
        );
    }

    #[test]
    fn legacy_unsealed_file_is_reset_not_quarantined_when_the_mac_key_is_unreadable() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        GrantStore::load_or_default(dir.path()).unwrap().save();
        write_legacy_grants(
            dir.path(),
            vec![GrantRecord::plugin_capability(
                "assistant",
                ws.path(),
                crate::app::permissions::Capability::FsRead,
                Decision::Allow,
            )],
        );
        std::fs::write(
            dir.path().join("permission-audit.jsonl"),
            "{\"kind\":\"grant\",\"decision\":\"allow\"}\n",
        )
        .unwrap();
        let _denied = crate::broker::host_key::UnreadableMacKey::acquire();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let resealed = std::fs::read_to_string(dir.path().join("grants.toml")).unwrap();
        assert!(
            resealed.contains("# plexi-mac:"),
            "unverified legacy grants are resealed empty: {resealed}"
        );
        assert!(
            !resealed.contains("fs.read"),
            "unverified legacy rows are not adopted: {resealed}"
        );
        assert!(dir.path().join("grants.toml.before-key-rotation").is_file());
        assert_no_untrusted(dir.path());
        assert!(monitor.store().records().is_empty());
        assert!(
            monitor.open_needs_you().iter().all(
                |row| row.kind != NeedsYouKind::Integrity && row.kind != NeedsYouKind::Keychain
            ),
            "{:?}",
            monitor.open_needs_you()
        );
    }

    #[test]
    fn startup_reads_the_key_and_slots_once_per_profile() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        {
            seal_profile_grant(dir.path(), ws.path());
            super::super::integrity::mark_clean_shutdown(dir.path());
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            monitor
                .file_needs_you(NeedsYouFile {
                    kind: NeedsYouKind::Question,
                    actor: crate::broker::principal::RecordOwner::requester(
                        &crate::broker::principal::Principal::agent("agent:test").unwrap(),
                    ),
                    resource: "task-1".to_string(),
                    summary: "Which branch?".to_string(),
                    expires_at: None,
                    run_tag: Some("q-1".to_string()),
                })
                .unwrap();
            super::super::integrity::mark_clean_shutdown(dir.path());
        }

        // Simulate a fresh process start by clearing the in-memory session_mac cache
        // and counting backend Keychain get calls during PermissionMonitor::open.
        crate::broker::host_key::clear_session_mac_for_test();
        crate::broker::host_key::reset_backend_get_calls();
        crate::broker::seal::forget_authority(dir.path());

        let reopened = PermissionMonitor::open(TEST_HOST, dir.path());
        assert_eq!(
            crate::broker::host_key::backend_get_calls(),
            3,
            "expected one read each of the MAC key and both authority slots"
        );
        assert_eq!(reopened.open_needs_you().len(), 1);
        assert_eq!(reopened.open_needs_you()[0].summary, "Which branch?");
    }

    #[test]
    fn unreadable_mac_key_rotates_and_resets_needs_you_without_quarantine_or_integrity() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        {
            seal_profile_grant(dir.path(), ws.path());
            super::super::integrity::mark_clean_shutdown(dir.path());
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            monitor
                .file_needs_you(NeedsYouFile {
                    kind: NeedsYouKind::Question,
                    actor: crate::broker::principal::RecordOwner::requester(
                        &crate::broker::principal::Principal::agent("agent:test").unwrap(),
                    ),
                    resource: "task-rotate".to_string(),
                    summary: "Question sealed with previous key".to_string(),
                    expires_at: None,
                    run_tag: Some("q-rotate".to_string()),
                })
                .unwrap();
            super::super::integrity::mark_clean_shutdown(dir.path());
        }

        let _denied = crate::broker::host_key::UnreadableMacKey::acquire();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(
            monitor.open_needs_you().is_empty(),
            "key rotation must not file NeedsYouKind::Integrity or leave stale items: {:?}",
            monitor.open_needs_you()
        );
        assert!(
            dir.path()
                .join("host")
                .join("needs-you.json.before-key-rotation")
                .is_file(),
            "previous needs-you.json must be copied aside before rotation"
        );
        assert!(
            dir.path().join("host").join("needs-you.json").is_file(),
            "rotated profile must have a freshly sealed needs-you.json"
        );
        assert_no_untrusted(dir.path());
        assert_no_untrusted(&dir.path().join("host"));
    }

    #[test]
    fn unreadable_mac_key_with_delete_prompt_leaves_needs_you_in_place_and_restores_on_unlock() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        {
            seal_profile_grant(dir.path(), ws.path());
            super::super::integrity::mark_clean_shutdown(dir.path());
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            monitor
                .file_needs_you(NeedsYouFile {
                    kind: NeedsYouKind::Question,
                    actor: crate::broker::principal::RecordOwner::requester(
                        &crate::broker::principal::Principal::agent("agent:test").unwrap(),
                    ),
                    resource: "task-unlock".to_string(),
                    summary: "Keep me across keychain prompt".to_string(),
                    expires_at: None,
                    run_tag: Some("q-unlock".to_string()),
                })
                .unwrap();
            super::super::integrity::mark_clean_shutdown(dir.path());
        }

        let _denied = crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert_eq!(
            monitor.open_needs_you().len(),
            1,
            "only the single Keychain item should be open while key is unreadable: {:?}",
            monitor.open_needs_you()
        );
        assert_eq!(monitor.open_needs_you()[0].kind, NeedsYouKind::Keychain);
        assert!(
            dir.path().join("host").join("needs-you.json").is_file(),
            "needs-you.json must stay in place when the key is unreadable"
        );
        assert_no_untrusted(dir.path());
        assert_no_untrusted(&dir.path().join("host"));

        let keychain_id = monitor.open_needs_you()[0].id.clone();
        monitor
            .resolve_needs_you_for_test(&keychain_id, true)
            .expect("interactive unlock succeeds");

        let open = monitor.open_needs_you();
        assert_eq!(
            open.len(),
            1,
            "persisted question must be restored after interactive keychain unlock: {open:?}"
        );
        assert_eq!(open[0].kind, NeedsYouKind::Question);
        assert_eq!(open[0].summary, "Keep me across keychain prompt");
        assert_no_untrusted(dir.path());
        assert_no_untrusted(&dir.path().join("host"));
    }

    #[test]
    fn ad_hoc_rebuild_rotates_on_startup_and_a_later_allow_persists() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let _adhoc = crate::broker::host_key::RebuildStableAccess::set(false);
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        crate::broker::host_key::simulate_new_code_identity();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(
            monitor
                .open_needs_you()
                .iter()
                .all(|row| row.kind != NeedsYouKind::Keychain),
            "{:?}",
            monitor.open_needs_you()
        );
        assert!(monitor.store().records().is_empty());
        let req = PermissionRequest::plugin_capability(
            "my-app",
            ws.path(),
            crate::app::permissions::Capability::NetHttp,
        );
        assert_eq!(monitor.store().evaluate(&req, None), Decision::Ask);
        let Admission::Required { pending_request_id } = monitor.admit(AdmitRequest {
            call_id: "c-rotate",
            tool: "host.files.read",
            input_json: "{}",
            principal: &crate::broker::principal::Principal::agent("agent:test")
                .expect("named agent"),
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: ws.path(),
            context_id: 1,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::HostTool,
        }) else {
            panic!("ask after reset");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Always)
            .expect("allow persists after rotation");
        let audit = std::fs::read_to_string(dir.path().join("permission-audit.jsonl")).unwrap();
        assert!(
            audit.contains("allow_until"),
            "a persisted allow is audited: {audit}"
        );
        let reloaded = GrantStore::load_or_default(dir.path()).unwrap();
        assert!(
            reloaded
                .records()
                .iter()
                .any(|record| record.decision == Decision::Allow),
            "the allow is on disk"
        );
    }

    #[test]
    fn failed_always_save_is_not_audited_as_an_allow() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let before_grants = std::fs::read(dir.path().join("grants.toml")).unwrap();
        let before_audit =
            std::fs::read_to_string(dir.path().join("permission-audit.jsonl")).unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let _denied = crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        let Admission::Required { pending_request_id } = monitor.admit(AdmitRequest {
            call_id: "c-save",
            tool: "host.files.read",
            input_json: "{}",
            principal: &crate::broker::principal::Principal::agent("agent:test")
                .expect("named agent"),
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: ws.path(),
            context_id: 1,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::HostTool,
        }) else {
            panic!("first call asks");
        };
        let error = monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Always)
            .expect_err("unreadable key cannot seal the grant");
        assert!(error.contains("grant was not saved"), "{error}");
        assert!(error.contains("not denied"), "{error}");
        assert!(!error.contains("allow_always"), "{error}");
        let audit = std::fs::read_to_string(dir.path().join("permission-audit.jsonl")).unwrap();
        assert_eq!(
            audit, before_audit,
            "a grant that was not stored is not an allow_until row"
        );
        assert!(
            !audit.contains("allow_always"),
            "audit must not record allow_always: {audit}"
        );
        assert_eq!(
            std::fs::read(dir.path().join("grants.toml")).unwrap(),
            before_grants,
            "the grant file is unchanged"
        );
        assert!(
            monitor
                .list_pending()
                .iter()
                .any(|row| row.pending_request_id == pending_request_id),
            "the ask stays open so the person can retry"
        );
    }

    fn ask_to_read_files(
        monitor: &PermissionMonitor,
        workspace: &Path,
        call_id: &str,
    ) -> Admission {
        monitor.admit(AdmitRequest {
            call_id,
            tool: "host.files.read",
            input_json: "{}",
            principal: &crate::broker::principal::Principal::agent("agent:test")
                .expect("named agent"),
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: workspace,
            context_id: 1,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::HostTool,
        })
    }

    fn grant_ids(monitor: &PermissionMonitor) -> std::collections::BTreeSet<String> {
        monitor
            .store()
            .records()
            .iter()
            .map(|record| record.grant_id.clone())
            .collect()
    }

    /// Stint 1850: the host dies between the two durable writes of an Allow
    /// always. Every grant the restarted host holds is in the sealed audit
    /// log, and the decision that never finished is asked again.
    #[test]
    fn a_host_death_mid_always_decision_leaves_no_unaudited_grant() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let known = grant_ids(&monitor);
        let pending = pending_of(ask_to_read_files(&monitor, ws.path(), "c-dies"));
        monitor.die_mid_decision(true);
        monitor
            .approve_pending(&pending, ApprovalChoice::Always)
            .expect_err("the host died mid-decision");
        drop(monitor);

        let restarted = PermissionMonitor::open_profile(dir.path()).unwrap();
        let audit_path = dir.path().join("permission-audit.jsonl");
        crate::broker::seal::verify_audit(TEST_HOST, &audit_path)
            .expect("the audit log still verifies after the death");
        let audit = std::fs::read_to_string(&audit_path).unwrap();
        let unaudited: Vec<String> = grant_ids(&restarted)
            .into_iter()
            .filter(|id| !known.contains(id) && !audit.contains(id.as_str()))
            .collect();
        assert!(
            unaudited.is_empty(),
            "the restarted host holds grants the audit log never recorded: {unaudited:?}"
        );
        assert!(
            matches!(
                ask_to_read_files(&restarted, ws.path(), "c-after"),
                Admission::Required { .. }
            ),
            "the decision that never finished is asked again"
        );
    }

    /// Every fact in the sealed audit log, oldest first.
    fn sealed_audit_facts(dir: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(dir.join("permission-audit.jsonl"))
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let envelope: serde_json::Value = serde_json::from_str(line).unwrap();
                serde_json::from_str(envelope["fact"].as_str().unwrap()).unwrap()
            })
            .collect()
    }

    /// A directory in the file's place fails the sealed write's rename. The
    /// audit log is another file and still appends.
    fn make_grants_unwritable(dir: &Path) {
        let grants = dir.join("grants.toml");
        std::fs::remove_file(&grants).unwrap();
        std::fs::create_dir(&grants).unwrap();
    }

    #[test]
    fn grant_capability_id_publishes_nothing_after_a_failed_save() {
        let _key = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let workspace = ws.path().canonicalize().unwrap();
        let capability = crate::app::permissions::Capability::NetHttp.as_str();
        let plugin = "capability-save-failure";
        let decision = || {
            stored_capability_decision(
                monitor.store().records(),
                plugin,
                "",
                &workspace,
                capability,
                monitor.now_secs(),
            )
        };
        assert_eq!(decision(), None);
        make_grants_unwritable(dir.path());
        let evidence = DecisionEvidence::for_test(capability, "allow");
        let error = monitor
            .grant_capability_id(
                evidence.admit(capability, "allow").unwrap(),
                plugin,
                "",
                &workspace,
                capability,
                Decision::Allow,
            )
            .unwrap_err();
        assert!(error.contains("grant was not saved"), "{error}");
        assert_eq!(
            decision(),
            None,
            "a grant that was never sealed is not live"
        );
    }

    /// Stint 1279 A2b: an allow answers only the package it was given to; a
    /// pre-binding allow answers none; a denial, old or new, answers every
    /// package; and a click for one package keeps another package's allow.
    #[test]
    fn capability_rows_bind_the_package_and_denials_cover_every_package() {
        let monitor = PermissionMonitor::ephemeral();
        let ws = tempfile::tempdir().unwrap();
        let ws = ws.path().canonicalize().unwrap();
        let decision = |cap: &str, package: &str| monitor.capability_decision("p", package, &ws, cap);
        let grant = |cap: &str, package: &str, decision: Decision| {
            let evidence = DecisionEvidence::for_test(cap, "click");
            monitor
                .grant_capability_id(evidence.admit(cap, "click").unwrap(), "p", package, &ws, cap, decision)
                .unwrap();
        };
        grant("clipboard.write", "pkg-a", Decision::Allow);
        assert_eq!(decision("clipboard.write", "pkg-a"), Some(Decision::Allow));
        assert_eq!(decision("clipboard.write", "pkg-b"), None, "another package inherits nothing");
        grant("clipboard.write", "pkg-b", Decision::Allow);
        assert_eq!(decision("clipboard.write", "pkg-a"), Some(Decision::Allow), "a's allow stays");

        monitor.store().record(GrantRecord::capability_id(
            "p", &ws, "net.http", Decision::Allow, GrantSource::User,
        ));
        assert_eq!(decision("net.http", "pkg-a"), None, "a pre-binding allow answers no package");

        grant("clipboard.write", "pkg-a", Decision::Deny);
        assert_eq!(decision("clipboard.write", "pkg-a"), Some(Decision::Deny));
        assert_eq!(decision("clipboard.write", "pkg-c"), Some(Decision::Deny), "a denial covers the id");
        monitor.store().record(GrantRecord::capability_id(
            "p", &ws, "fs.read", Decision::Deny, GrantSource::User,
        ));
        assert_eq!(decision("fs.read", "pkg-a"), Some(Decision::Deny), "a pre-binding denial stands");
    }

    #[test]
    fn commit_capability_mint_publishes_nothing_after_a_failed_save() {
        let _key = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let workspace = ws.path().canonicalize().unwrap();
        let capability = crate::app::permissions::Capability::Timer;
        let plugin = super::super::principal::PluginInstance::new("manifest-save-failure", None);
        let (_, mint) =
            monitor.plan_plugin_permissions(&plugin, "", &workspace, &[capability].into(), Vec::new());
        let decision = || {
            stored_capability_decision(
                monitor.store().records(),
                &plugin.plugin_id,
                "",
                &workspace,
                capability.as_str(),
                monitor.now_secs(),
            )
        };
        assert_eq!(decision(), None, "planning leaves no row");
        make_grants_unwritable(dir.path());
        let error = monitor.commit_capability_mint(mint).unwrap_err();
        assert!(error.contains("grant was not saved"), "{error}");
        assert_eq!(
            decision(),
            None,
            "a grant that was never sealed is not live"
        );
    }

    /// Stint 1850: for every allow, the audit row is on disk before the grant
    /// exists anywhere. Stopped between the two, the row is there and the
    /// store holds nothing new, so no use can rest on an unaudited grant.
    #[test]
    fn an_allow_is_in_the_audit_log_before_the_grant_exists() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        for (choice, label) in [
            (ApprovalChoice::Once, "allow_once"),
            (ApprovalChoice::Session, "allow_session"),
            (ApprovalChoice::Always, "allow_until"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ws = tempfile::tempdir().unwrap();
            seal_profile_grant(dir.path(), ws.path());
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            let known = grant_ids(&monitor);
            let pending = pending_of(ask_to_read_files(&monitor, ws.path(), "c-order"));
            monitor.die_mid_decision(true);
            monitor
                .approve_pending(&pending, choice)
                .expect_err("stopped between the writes");
            assert!(
                sealed_audit_facts(dir.path())
                    .iter()
                    .any(|fact| fact["kind"] == "grant" && fact["decision"] == label),
                "{label}: the row is written first"
            );
            assert_eq!(
                grant_ids(&monitor),
                known,
                "{label}: no grant exists before its row"
            );
        }
    }

    /// Stint 1850, the failure on the other side: the row is written and then
    /// the grant cannot be stored. The log says so, nothing is honoured, and
    /// the ask stays open.
    #[test]
    fn an_audited_always_that_cannot_be_stored_is_voided_and_not_honoured() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let known = grant_ids(&monitor);
        let pending = pending_of(ask_to_read_files(&monitor, ws.path(), "c-unstored"));
        make_grants_unwritable(dir.path());

        let error = monitor
            .approve_pending(&pending, ApprovalChoice::Always)
            .expect_err("the grant file cannot be replaced");
        assert!(error.contains("grant was not saved"), "{error}");
        assert!(error.contains("not denied"), "{error}");

        let facts = sealed_audit_facts(dir.path());
        let granted = facts
            .iter()
            .position(|fact| fact["kind"] == "grant" && fact["decision"] == "allow_until")
            .expect("the allow was audited before the save was tried");
        let allow = &facts[granted];
        let void = facts[granted + 1..]
            .iter()
            .find(|fact| {
                fact["kind"] == "revoke"
                    && fact["grant_id"] == allow["grant_id"]
                    && fact["decision"] == "not_saved"
            })
            .unwrap_or_else(|| panic!("no later row voids the unstored grant: {facts:?}"));
        assert_eq!(allow["call_id"], "c-unstored");
        assert_eq!(
            void["call_id"], allow["call_id"],
            "a trace filtered by call keeps the allow and its correction together"
        );
        crate::broker::seal::verify_audit(TEST_HOST, &dir.path().join("permission-audit.jsonl"))
            .expect("the audit log verifies");
        assert_eq!(grant_ids(&monitor), known, "nothing is honoured in memory");
        assert!(
            monitor
                .list_pending()
                .iter()
                .any(|row| row.pending_request_id == pending),
            "the ask stays open so the person can retry"
        );
    }

    /// Stint 1850 (Codex on #3433): the row that voids an unstored grant
    /// takes `admission`, and an admission takes `admission` and then the
    /// store. A decision still holding the store there waits on the admission
    /// for good, and the admission on it. The contender stands in for that
    /// admission and gives up after a bound.
    #[test]
    fn voiding_an_unstored_grant_never_holds_the_store_against_an_admission() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let pending = pending_of(ask_to_read_files(&monitor, ws.path(), "c-contended"));
        make_grants_unwritable(dir.path());

        let (save_failed, on_save_failed) = std::sync::mpsc::channel::<()>();
        let (admission_held, on_admission_held) = std::sync::mpsc::channel::<()>();
        *monitor.unsaved_grant_hook.lock().unwrap() = Some(Box::new(move || {
            let _ = save_failed.send(());
            let _ = on_admission_held.recv();
        }));
        let bound = crate::testing::load_aware_timeout(Duration::from_secs(2));
        let worker = monitor.clone_for_test();
        let contender = thread::spawn(move || {
            on_save_failed
                .recv_timeout(bound)
                .expect("the save failed and the decision reached its void row");
            let admission = worker.hold_admission();
            admission_held.send(()).unwrap();
            let deadline = std::time::Instant::now() + bound;
            let mut store_free = false;
            while !store_free && std::time::Instant::now() < deadline {
                store_free = !matches!(
                    worker.store.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                );
                if !store_free {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            drop(admission);
            store_free
        });
        // The decision runs here: the test keychain belongs to this thread.
        let error = monitor
            .approve_pending(&pending, ApprovalChoice::Always)
            .expect_err("the grant file cannot be replaced");
        assert!(error.contains("grant was not saved"), "{error}");
        assert!(
            contender.join().unwrap(),
            "the decision held the store while it waited for admission"
        );
        assert!(
            sealed_audit_facts(dir.path())
                .iter()
                .any(|fact| fact["kind"] == "revoke" && fact["decision"] == "not_saved"),
            "the void row is written once the admission lets go"
        );
    }

    /// An allow whose audit row cannot be written is not shown as granted by
    /// the in-memory audit window either.
    #[test]
    fn an_allow_the_audit_log_cannot_take_is_not_remembered_as_granted() {
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let known = grant_ids(&monitor);
        let pending = pending_of(ask_to_read_files(&monitor, ws.path(), "c-unwritten"));
        let _denied = crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        monitor
            .approve_pending(&pending, ApprovalChoice::Always)
            .expect_err("an unreadable key cannot seal the audit row");
        assert!(
            monitor
                .audit_records()
                .iter()
                .all(|fact| fact.kind != "grant"),
            "the window shows a grant row the sealed log does not hold"
        );
        assert_eq!(grant_ids(&monitor), known);
    }

    /// A keychain that blocks in SetAccess, or in every call, must not keep
    /// host startup from answering. Startup also must not call an ACL edit.
    #[test]
    fn blocking_keychain_still_lets_host_startup_become_ready() {
        use crate::broker::host_key::{
            acl_mutations, keychain_block_expired, BlockingKeychain, STARTUP_KEYCHAIN_DEADLINE,
        };
        let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
        let bound =
            crate::testing::load_aware_timeout(STARTUP_KEYCHAIN_DEADLINE + Duration::from_secs(2));

        {
            let dir = tempfile::tempdir().unwrap();
            let ws = tempfile::tempdir().unwrap();
            seal_profile_grant(dir.path(), ws.path());
            let _denied = crate::broker::host_key::UnreadableMacKey::acquire();
            let _block = BlockingKeychain::set_access();
            let started = std::time::Instant::now();
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            let elapsed = started.elapsed();
            assert!(
                elapsed < bound,
                "set-access block held startup for {elapsed:?}; budget {bound:?}"
            );
            assert!(
                !keychain_block_expired(),
                "startup waited out the mock instead of returning on the keychain deadline"
            );
            assert_eq!(acl_mutations(), 0, "startup called an ACL-mutating API");
            assert!(
                monitor
                    .open_needs_you()
                    .iter()
                    .all(|row| row.kind != NeedsYouKind::Keychain),
                "startup rotated without calling an ACL-mutating API: {:?}",
                monitor.open_needs_you()
            );
            command_socket_answers_ready(dir.path());
        }

        {
            let dir = tempfile::tempdir().unwrap();
            let ws = tempfile::tempdir().unwrap();
            seal_profile_grant(dir.path(), ws.path());
            let before = std::fs::read(dir.path().join("grants.toml")).unwrap();
            let block = BlockingKeychain::any_call();
            let started = std::time::Instant::now();
            let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
            let elapsed = started.elapsed();
            assert!(
                elapsed < bound,
                "a blocking keychain call held startup for {elapsed:?}; budget {bound:?}"
            );
            assert!(
                !keychain_block_expired(),
                "startup waited out the mock instead of returning on the keychain deadline"
            );
            assert_eq!(acl_mutations(), 0, "startup called an ACL-mutating API");
            assert_eq!(
                std::fs::read(dir.path().join("grants.toml")).unwrap(),
                before,
                "a timed-out keychain read must leave the grant file in place"
            );
            assert!(
                monitor.store().records().is_empty(),
                "grants stay unloaded when the keychain does not answer"
            );
            let open = monitor.open_needs_you();
            assert_eq!(open.len(), 1, "{open:?}");
            assert_eq!(open[0].kind, NeedsYouKind::Keychain);
            assert_eq!(open[0].summary, KEYCHAIN_ACCESS_SUMMARY);
            let id = open[0].id.clone();
            command_socket_answers_ready(dir.path());
            drop(block);
            monitor
                .resolve_needs_you_for_test(&id, true)
                .expect("the keychain needs-you item is resolvable once the call returns");
            assert!(
                monitor.open_needs_you().is_empty(),
                "{:?}",
                monitor.open_needs_you()
            );
            let req = PermissionRequest::plugin_capability(
                "my-app",
                ws.path(),
                crate::app::permissions::Capability::NetHttp,
            );
            assert_eq!(monitor.store().evaluate(&req, None), Decision::Allow);
        }
    }

    fn command_socket_answers_ready(profile: &Path) {
        use std::io::{BufRead, BufReader, Write};
        let endpoint = {
            #[cfg(unix)]
            {
                profile.join("notify.sock")
            }
            #[cfg(windows)]
            {
                let _ = profile;
                std::path::PathBuf::from(format!(r"\\.\pipe\plexi-ready-{}", uuid::Uuid::new_v4()))
            }
        };
        let listener =
            crate::platform::ipc::IpcListener::bind(&endpoint).expect("bind command socket");
        let server = thread::spawn(move || {
            let stream = listener.incoming().next().unwrap().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let response = request["response_file"].as_str().unwrap();
            assert!(crate::rpc::ReplyRegistry::register(
                response,
                reader.into_inner()
            ));
            assert!(crate::rpc::write_json_response(
                response,
                serde_json::json!([])
            ));
        });
        let response_file = crate::rpc::response_file_in(profile, "host-status", "json");
        let request = plexi_protocol::HostRequest::ListPanes {
            response_file: response_file.clone(),
            context_id: None,
        };
        let mut payload = serde_json::to_string(&request).unwrap();
        payload.push('\n');
        #[cfg(unix)]
        let mut stream = crate::platform::ipc::IpcStream::connect(&endpoint).unwrap();
        #[cfg(windows)]
        let mut stream =
            crate::platform::ipc::connect_timeout(&endpoint, Duration::from_secs(2)).unwrap();
        stream.write_all(payload.as_bytes()).unwrap();
        crate::rpc::register_client_stream(response_file.clone(), stream);
        let body = crate::rpc::poll_string(&response_file, Some(Duration::from_secs(2)))
            .unwrap_or_else(|error| panic!("host startup reached ready: {error}"));
        let panes: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert!(panes.is_empty(), "{panes:?}");
        server.join().unwrap();
    }

    fn seal_profile_grant(dir: &Path, workspace: &Path) {
        let monitor = PermissionMonitor::open_profile(dir).unwrap();
        {
            let mut store = monitor.store();
            store.record(GrantRecord::plugin_capability(
                "my-app",
                workspace,
                crate::app::permissions::Capability::NetHttp,
                Decision::Allow,
            ));
            store.try_save().expect("seal profile grant");
        }
        monitor.note_denial(
            &crate::broker::principal::RecordOwner::stored(
                crate::broker::ActorType::Agent,
                "actor",
            ),
            "c1",
            "res",
            "op",
            "denied",
        );
        // This helper is a finished host session. A dirty running stamp would
        // make the next open look like a crash on top of the keychain prompt.
        crate::broker::integrity::mark_clean_shutdown(dir);
    }

    fn write_legacy_grants(dir: &Path, records: Vec<GrantRecord>) {
        let body = toml::to_string_pretty(&super::super::GrantStoreData { records }).unwrap();
        assert!(
            !body.contains("# plexi-mac:"),
            "fixture must be unsealed: {body}"
        );
        std::fs::write(dir.join("grants.toml"), body).unwrap();
    }

    fn write_legacy_permissions(dir: &Path, workspace: &Path) {
        let key = format!("sample::{}::fs.write", workspace.display());
        let body = format!("[entries]\n\"{key}\" = \"green\"\n");
        std::fs::write(dir.join("permissions.toml"), body).unwrap();
    }

    fn seal_one_grant(dir: &Path) {
        let ws = tempfile::tempdir().unwrap();
        let mut store = GrantStore::load_or_default(dir).unwrap();
        store.record(GrantRecord::plugin_capability(
            "my-app",
            ws.path(),
            crate::app::permissions::Capability::NetHttp,
            Decision::Allow,
        ));
        store.save();
        assert!(dir.join("grants.toml").is_file());
        // A saved grant refreshes the running stamp. The next open is a
        // restart, so the fixture must look like a clean exit. An edit after
        // this point is a profile change while the host was down.
        crate::broker::integrity::mark_clean_shutdown(dir);
    }

    fn strip_mac(path: &Path) {
        let text = std::fs::read_to_string(path).unwrap();
        let body = text
            .lines()
            .filter(|line| !line.starts_with("# plexi-mac:"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(path, format!("{body}\n")).unwrap();
    }

    fn corrupt_mac(path: &Path) {
        let text = std::fs::read_to_string(path).unwrap();
        let body = text
            .lines()
            .filter(|line| !line.starts_with("# plexi-mac:"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(path, format!("{body}\n# plexi-mac:00\n")).unwrap();
    }

    fn assert_no_untrusted(dir: &Path) {
        let names = dir_names(dir);
        assert!(
            names.iter().all(|name| !name.contains(".untrusted-")),
            "{names:?}"
        );
    }

    fn assert_grants_quarantined(dir: &Path, monitor: &PermissionMonitor) {
        assert!(
            !dir.join("grants.toml").is_file(),
            "tampered grants.toml must be quarantined"
        );
        let names = dir_names(dir);
        assert!(
            names
                .iter()
                .any(|name| name.starts_with("grants.toml.untrusted-")),
            "{names:?}"
        );
        assert!(
            monitor
                .open_needs_you()
                .iter()
                .any(|row| row.kind == NeedsYouKind::Integrity && row.resource == "grants.toml"),
            "{:?}",
            monitor.open_needs_you()
        );
    }

    fn integrity_resources(monitor: &PermissionMonitor) -> Vec<String> {
        monitor
            .open_needs_you()
            .into_iter()
            .filter(|row| row.kind == NeedsYouKind::Integrity)
            .map(|row| row.resource)
            .collect()
    }

    fn sorted_integrity_resources(monitor: &PermissionMonitor) -> Vec<String> {
        let mut resources = integrity_resources(monitor);
        resources.sort();
        resources
    }

    fn dir_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn audit_memory_window_is_bounded_and_keeps_the_newest_rows() {
        let monitor = PermissionMonitor::ephemeral();
        let total = AUDIT_MEM_CAP + 25;
        for n in 0..total {
            monitor.note_denial(
                &crate::broker::principal::RecordOwner::stored(
                    crate::broker::ActorType::Agent,
                    "pane:1",
                ),
                &format!("call-{n}"),
                "res",
                "",
                "deny",
            );
        }
        let rows = monitor.audit_records();
        assert_eq!(rows.len(), AUDIT_MEM_CAP);
        assert_eq!(rows.first().unwrap().call_id, "call-25");
        assert_eq!(rows.last().unwrap().call_id, format!("call-{}", total - 1));
    }

    #[test]
    fn for_profile_concurrent_with_exclusive_host_key_does_not_deadlock() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let path_a = dir_a.path().to_path_buf();
        let path_b = dir_b.path().to_path_buf();

        // Taking `ExclusiveHostKey` queues behind every other test that holds
        // the process-wide test lock, so how long that takes measures suite
        // load, not a deadlock. Only the work done while holding the key is
        // timed: that is where `for_profile` could wait on itself.
        let (exclusive_held_tx, exclusive_held_rx) = std::sync::mpsc::sync_channel(1);
        let (exclusive_done_tx, exclusive_done_rx) = std::sync::mpsc::sync_channel(1);
        let (unguarded_done_tx, unguarded_done_rx) = std::sync::mpsc::sync_channel(1);

        std::thread::spawn(move || {
            let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
            let _denied = crate::broker::host_key::UnreadableMacKey::acquire();
            let _ = exclusive_held_tx.send(());
            std::thread::sleep(Duration::from_millis(25));
            let _monitor = PermissionMonitor::for_profile(&path_a).unwrap();
            let _ = exclusive_done_tx.send(());
        });

        exclusive_held_rx
            .recv()
            .expect("exclusive holder thread ended before holding the host key");
        std::thread::spawn(move || {
            let _monitor = PermissionMonitor::for_profile(&path_b).unwrap();
            let _ = unguarded_done_tx.send(());
        });

        // The holder finishing proves it released the key. The other thread may
        // then still queue behind unrelated tests, so its wait is only a hang
        // guard, far above any load delay.
        exclusive_done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("exclusive holder deadlocked between ExclusiveHostKey and PermissionMonitor::for_profile");
        unguarded_done_rx
            .recv_timeout(Duration::from_secs(120))
            .expect("unguarded for_profile never finished after the exclusive holder released the host key");
    }

    #[test]
    fn clip_id_grant_is_resource_scoped_and_does_not_cover_other_clips() {
        let monitor = PermissionMonitor::ephemeral();
        let workspace = tempfile::tempdir().unwrap();

        let caller = super::super::principal::Principal::agent("agent:clip-caller").unwrap();
        let admit_clip = |call_id: &str, clip_id: &str, preset: &str| {
            let input = serde_json::json!({
                "clip_id": clip_id,
                "crop_preset": preset,
                "expected_revision": "rev-1",
                "operation_id": format!("op-{call_id}"),
            })
            .to_string();
            let request = AdmitRequest {
                call_id,
                tool: "clip-editor-probe__clip.crop",
                input_json: &input,
                principal: &caller,
                actor_scope: ActorScope::User,
                trust_origin: "host",
                workspace_root: workspace.path(),
                context_id: 1,
                package_id: "clip-editor-probe",
                instance_id: 2,
                target_type: TargetType::PluginConnector,
            };
            monitor.admit_tool(&request, &crate::broker::permit::ToolSubject::Unbound(None))
        };

        // Ask for clip "intro" and grant session-wide tool allowance (`AllowTool`)
        let pending_intro = match admit_clip("c1", "intro", "9:16") {
            Err(ToolRefusal::Required(pending_request_id)) => pending_request_id,
            _ => panic!("expected Required for intro"),
        };
        monitor
            .approve_pending(&pending_intro, ApprovalChoice::AllowTool)
            .unwrap();

        // Different preset on the SAME clip ("intro") is covered by AllowTool
        match admit_clip("c2", "intro", "1:1") {
            Ok(ToolAdmission {
                resource_scope,
                resource_id,
                ..
            }) => {
                assert_eq!(resource_scope, ResourceScope::Document);
                assert_eq!(resource_id.as_deref(), Some("intro"));
            }
            _ => panic!("expected Proceed for intro"),
        }

        // Different clip ("outro") is NOT covered and still requires its own approval
        match admit_clip("c3", "outro", "9:16") {
            Err(ToolRefusal::Required(_)) => {}
            _ => panic!("expected Required for outro"),
        }
    }

    #[test]
    fn structured_question_never_mints_grant_refuses_unauthenticated_agent_and_persists_continuation(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(dir.path()).unwrap();
        let records_before = monitor.store().records().len();

        let details = NeedsYouDetails {
            choices: vec!["16:9".to_string(), "9:16".to_string(), "1:1".to_string()],
            allow_free_text: false,
            preview_refs: vec!["clip:intro@0..3000ms".to_string()],
            correlation_id: Some("corr-crop-intro".to_string()),
            session_id: Some("sess-pi-1".to_string()),
            context_id: Some(1),
            pane_id: Some(7),
            expected_revision: Some("rev-1".to_string()),
            ..Default::default()
        };
        let qid = monitor
            .file_needs_you_with_details(
                NeedsYouFile {
                    kind: NeedsYouKind::Question,
                    actor: crate::broker::principal::RecordOwner::Host("pane:7".to_string()),
                    resource: "intro".to_string(),
                    summary: "Which crop preset for intro?".to_string(),
                    expires_at: None,
                    run_tag: Some("op-crop-intro".to_string()),
                },
                Some(details),
            )
            .unwrap();

        // Continuation starts in WaitingUser
        let cont = monitor.host_records().run("corr-crop-intro").unwrap();
        assert_eq!(cont.state, ContinuationState::WaitingUser);
        assert_eq!(cont.needs_you_id.as_deref(), Some(qid.as_str()));
        assert_eq!(cont.expected_revision.as_deref(), Some("rev-1"));

        // 1. Evidence for another answer settles nothing
        let forged = monitor.answer_needs_you_decided(
            DecisionEvidence::for_test(&qid, "16:9"),
            &qid,
            "9:16",
        );
        assert_eq!(forged, Err(NeedsYouResolveError::Refused));
        assert!(monitor
            .host_records()
            .question(&qid)
            .unwrap()
            .resolution
            .is_none());

        // 2. Invalid choice when allow_free_text=false is rejected
        let invalid = monitor.answer_needs_you_decided(
            DecisionEvidence::for_test(&qid, "21:9"),
            &qid,
            "21:9",
        );
        assert!(matches!(invalid, Err(NeedsYouResolveError::Failed(_))));

        // 3. The desktop answer settles the question once
        let receipt = monitor
            .answer_needs_you_decided(DecisionEvidence::for_test(&qid, "9:16"), &qid, "9:16")
            .unwrap();
        assert_eq!(receipt.resolution, NeedsYouResolution::Approved);
        assert!(!receipt.already);
        assert_eq!(receipt.run_outcome, RunOutcome::Unblocked);

        // Answering a question NEVER writes a GrantRecord
        assert_eq!(monitor.store().records().len(), records_before);

        // Continuation reflects the human answer and Running (unblocked, ready to resume) state
        let cont_after = monitor.host_records().run(&qid).unwrap();
        assert_eq!(cont_after.answer.as_deref(), Some("9:16"));
        assert_eq!(cont_after.resolution, Some(NeedsYouResolution::Approved));
        assert_eq!(cont_after.state, ContinuationState::Running);

        // Complete the continuation with a receipt and verify it survives a profile reload
        monitor
            .complete_continuation(
                &cont_after.handle(),
                ContinuationState::Completed,
                Some(r#"{"ok":true,"revision_after":"rev-2"}"#.to_string()),
            )
            .unwrap();
        crate::broker::integrity::mark_clean_shutdown(dir.path());

        let reloaded = PermissionMonitor::reload_for_test(dir.path());
        let restored = reloaded.host_records().run("corr-crop-intro").unwrap();
        assert_eq!(restored.state, ContinuationState::Completed);
        assert_eq!(restored.answer.as_deref(), Some("9:16"));
        assert_eq!(
            restored.receipt.as_deref(),
            Some(r#"{"ok":true,"revision_after":"rev-2"}"#)
        );
    }

    #[test]
    fn fresh_profile_first_launch_files_no_integrity_items_even_without_secret_service() {
        let _unavailable = crate::broker::host_key::UnavailableHostKeyStore::acquire();
        let dir = tempfile::tempdir().unwrap();
        crate::broker::host_key::reset_backend_get_calls();

        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        assert!(
            monitor.open_needs_you().is_empty(),
            "first launch on an empty profile must not raise spurious Needs attention items: {:?}",
            monitor.open_needs_you()
        );
        let lookups = crate::broker::host_key::backend_get_calls();
        if cfg!(target_os = "macos") {
            assert!(lookups > 0, "macOS checks for an existing Keychain item");
        } else {
            assert_eq!(lookups, 0, "a fresh profile does not need Secret Service");
        }
        assert!(
            !dir.path().join("host").join("seal-state.json").exists(),
            "empty startup must not write an untrusted seal-state.json"
        );
        assert_no_untrusted(dir.path());
    }

    #[test]
    fn tampered_files_on_profile_still_file_integrity_when_secret_service_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        seal_profile_grant(dir.path(), ws.path());
        let args = r#"{"game_id":"game-1","move":"e2e4","expected_revision":0,"operation_id":"op-tamper"}"#;
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        let mut base = binding(&fingerprint_args(args).unwrap());
        base.session_id = Some(monitor.session_id().to_string());
        let _ = admit_of(&monitor, &base, args);
        crate::broker::integrity::mark_clean_shutdown(dir.path());
        drop(monitor);

        // Now simulate Secret Service disappearing while sealed files exist on disk.
        let _unavailable = crate::broker::host_key::UnavailableHostKeyStore::acquire();
        let reopened = PermissionMonitor::open_profile(dir.path()).unwrap();
        let open = reopened.open_needs_you();
        assert!(
            open.iter()
                .any(|row| row.kind == NeedsYouKind::Integrity && row.resource == "needs-you"),
            "existing sealed queue that cannot be verified must raise Queue integrity: {open:?}"
        );
        assert!(
            open.iter().any(|row| {
                row.kind == NeedsYouKind::Integrity && row.resource == "permission-audit.jsonl"
            }),
            "existing sealed audit log that cannot be verified must raise Integrity: {open:?}"
        );
    }
}

impl PermissionMonitor {
    #[cfg(test)]
    fn clone_for_test(self: &Arc<Self>) -> Arc<Self> {
        Arc::clone(self)
    }
}
