//! Characterisation matrix of current admission results (stint 1238).
//! The original matrix is preserved in commit 0e82ee62a.
//!
//! Read [`TABLE`] as the matrix: one line per runtime x effect family, one
//! cell per grant state in [`STATES`] order. Each cell names the outcome and
//! the mechanism that decided it. A cell carrying `.cut(..)` (and a
//! `// CUTOVER:` comment on its line) is today's behavior that the design in
//! `docs/prm/permissions-broker.md` ("The one broker") says must change; the
//! string is the expected post-cutover result. Nothing here fixes anything.
//!
//! Drivers that observe the cells:
//! - CPython file read and native WASM file write effects: this file.
//! - Launch materialization and capability requests: the original
//!   `python_runtime_admission_matrix` and `wasm_runtime_admission_matrix`.
//! - CLI/agent adapter and the shared event-subscription path: this file.
//! - Package source and identity ([`PROVENANCE`], stint 1279):
//!   `package_provenance_matrix_records_real_effects`.
//! - Same-ID path copies with a remembered grant in the pane context:
//!   `in_pane_path_open_after_uninstall_does_not_inherit_the_old_grant`
//!   and `in_pane_path_open_beside_a_nested_owner_does_not_inherit_its_grant`.
//!
//! Standalone pins outside the drivers:
//! - `raw_set_permission_socket_line_writes_no_grant` in
//!   `src/testing/agent_security_tests.rs` (stint 1272): no raw socket line,
//!   from a pane or from no pane, writes a capability grant.
//! - `socket_caller_with_no_pane_is_not_human` in
//!   `src/testing/agent_security_tests.rs` (stint 1271): a socket caller whose
//!   ancestry reaches no pane is not human; its `allow`/`reset` file Needs you
//!   and only a desktop click applies them.
//!
//! Drivers use in-memory grants or a temporary profile with the test host-key
//! backend. No network, no login keychain, no consent committed through a
//! synthetic UI route.

use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};

use plexi_protocol::{EventStreamDecl, PayloadMode, TriggerMode};

use crate::host::event_subscriptions::{
    HostSubscribeReply, HostSubscribeRequest, HostSubscriptionService, SubscriberAuthority,
};
use crate::host::plugin_timeline::{AdmittedScope, PluginTimeline};

use super::gate::{Admission, AdmitRequest, ApprovalChoice, PermissionMonitor};
use super::pane_authority::{Ceiling, LivePaneAuthority, PaneAuthority};
use super::principal::Principal;
use super::{
    ActorScope, Decision, ExactBinding, GrantDuration, GrantRecord, GrantSource, GrantStore,
    PermissionPosture, TargetType,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Runtime {
    /// CPython-in-WASM plugin pane (`LivePythonPane`).
    Python,
    /// Native WASM component plugin pane (`WasmPane`).
    Wasm,
    /// Agent pane or CLI caller reaching the broker as `ActorType::Agent`.
    Agent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    FsRead,
    FsWrite,
    Network,
    Secrets,
    CliExec,
    Ai,
    Clipboard,
    Events,
    Panes,
    /// Directed data pipes to other panes (`pipe.open`).
    Pipes,
    Notify,
    HostRead,
    /// A client connection to an MCP server the person configured.
    Mcp,
    PluginTools,
}

impl Family {
    pub(crate) const ALL: [Family; 14] = [
        Family::FsRead,
        Family::FsWrite,
        Family::Network,
        Family::Secrets,
        Family::CliExec,
        Family::Ai,
        Family::Clipboard,
        Family::Events,
        Family::Panes,
        Family::Pipes,
        Family::Notify,
        Family::HostRead,
        Family::Mcp,
        Family::PluginTools,
    ];
}

/// The brief's eight states, with `once` and `session` each split in two
/// because their replay and staleness behavior is exactly what the cutover
/// changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrantState {
    /// Not declared, nothing stored.
    None,
    /// An unconsumed one-shot allow.
    OnceFresh,
    /// A one-shot allow that has already been consumed.
    OnceUsed,
    /// A session allow from the running host session.
    SessionCurrent,
    /// A session allow carrying an earlier host session's id.
    SessionStale,
    /// A remembered (`Always`) allow.
    Remembered,
    /// A remembered deny.
    Denied,
    /// A remembered allow, then revoked through the monitor.
    Revoked,
    /// A remembered allow whose `expires_at` has passed.
    Expired,
    /// Declared by the manifest (plugins) or allowed by the agent posture
    /// (agents), with nothing stored.
    ManifestOnly,
}

pub(crate) const STATES: [GrantState; 10] = [
    GrantState::None,
    GrantState::OnceFresh,
    GrantState::OnceUsed,
    GrantState::SessionCurrent,
    GrantState::SessionStale,
    GrantState::Remembered,
    GrantState::Denied,
    GrantState::Revoked,
    GrantState::Expired,
    GrantState::ManifestOnly,
];

#[derive(Debug, Clone, Copy)]
enum PersistenceProbe {
    UnsignedFilePlanted,
    OlderSealedFileRestored,
    StampRemoved,
    StampRemovedWithOlderSealedFileRestored,
}

const PERSISTENCE: [(PersistenceProbe, Outcome); 4] = [
    (PersistenceProbe::UnsignedFilePlanted, Outcome::Ask),
    (PersistenceProbe::OlderSealedFileRestored, Outcome::Ask),
    (PersistenceProbe::StampRemoved, Outcome::Admit),
    (PersistenceProbe::StampRemovedWithOlderSealedFileRestored, Outcome::Ask),
];

impl PersistenceProbe {
    fn restart(self, profile: &Path, monitor: &PermissionMonitor) -> Arc<PermissionMonitor> {
        let path = profile.join("grants.toml");
        let remembered = std::fs::read_to_string(&path).unwrap();
        match self {
            Self::UnsignedFilePlanted => {
                let (body, _) = remembered.rsplit_once("# plexi-mac:").unwrap();
                std::fs::write(&path, body).unwrap();
            }
            Self::OlderSealedFileRestored | Self::StampRemovedWithOlderSealedFileRestored => {
                let id = monitor.store().records()[0].grant_id.clone();
                assert!(monitor.revoke_grant_id(&id).unwrap());
                super::integrity::mark_clean_shutdown(profile);
                std::fs::write(&path, remembered).unwrap();
            }
            Self::StampRemoved => {}
        }
        if matches!(self, Self::StampRemoved | Self::StampRemovedWithOlderSealedFileRestored) {
            std::fs::remove_file(profile.join("permission-integrity.toml")).unwrap();
        }
        PermissionMonitor::reload_for_test(profile)
    }

    fn check(self, runtime: Runtime, observed: Outcome, expected: Outcome) {
        println!("persistence {runtime:?} Remembered {self:?} {observed:?}");
        assert_eq!(observed, expected, "{runtime:?} Remembered {self:?}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Admit,
    /// A human decision is required before the effect runs.
    Ask,
    Deny,
    /// Agent attachment registers no subscription and raises no prompt.
    Skip,
}

/// Which mechanism decided a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mech {
    /// A stored `GrantStore` row, read once at launch by
    /// `PermissionMonitor::materialize_*` into the runtime's launch set.
    LaunchRow,
    /// The manifest declaration itself: `materialize_capability_ids`
    /// auto-minted an allow row (`GrantSource::Workspace`).
    ManifestAsGrant,
    /// `WasmPane`'s own `pending_capability_prompts` queue.
    WasmQueue,
    /// The checks in `consent.rs` that no exact grant answers: an undeclared
    /// capability is refused before the broker is asked (stint 1489), and a
    /// capability implicit when declared meets only a standing denial.
    PythonConsent,
    /// `PermissionMonitor::admit*` exact evaluation.
    MonitorAdmit,
    /// `HostSubscriptionService::classify_subscribe_request`, using the live
    /// monitor to admit stream members and claim any once grants.
    SubscriptionAdmission,
    /// `AgentHost::attach` admits stream members without a session id or posture.
    AgentAttachment,
    /// `WasmPane` decides each use from the live monitor; a use left
    /// undecided (revoked in the open pane) is refused and asks again.
    WasmLive,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Cell {
    pub outcome: Outcome,
    pub mech: Mech,
    /// Expected post-cutover result when today's result contradicts the design.
    pub cutover: Option<&'static str>,
}

impl Cell {
    const fn cut(self, expected: &'static str) -> Self {
        Self {
            cutover: Some(expected),
            ..self
        }
    }
}

const fn admit(mech: Mech) -> Cell {
    Cell {
        outcome: Outcome::Admit,
        mech,
        cutover: None,
    }
}

const fn ask(mech: Mech) -> Cell {
    Cell {
        outcome: Outcome::Ask,
        mech,
        cutover: None,
    }
}

const fn deny(mech: Mech) -> Cell {
    Cell {
        outcome: Outcome::Deny,
        mech,
        cutover: None,
    }
}

pub(crate) enum Row {
    Cells([Cell; 10]),
    /// The runtime has no such effect. The reason names why.
    NotApplicable(&'static str),
}

pub(crate) struct Line {
    pub runtime: Runtime,
    pub family: Family,
    /// Ids the driver probes. Every id must produce the whole row. `<ws>`
    /// stands for the test workspace root.
    pub ids: &'static [&'static str],
    pub row: Row,
}

const ROW: Mech = Mech::LaunchRow;
const PYCON: Mech = Mech::PythonConsent;
const QUEUE: Mech = Mech::WasmQueue;
const ADMIT: Mech = Mech::MonitorAdmit;
const SUBS: Mech = Mech::SubscriptionAdmission;
const ATTACH: Mech = Mech::AgentAttachment;

const ONCE_REPLAY: &str = "ask: a consumed one-shot must not authorize again";
const STALE_SESSION: &str = "ask: a grant from an earlier host session must not authorize";
const RUNTIME_QUEUE: &str = "ask through a broker pending request, not the WasmPane queue";

// Column order for every row below (see STATES):
//   none, once, once used, session, stale session, remembered, denied, revoked, expired, manifest-only

// Python consent capability (`consent::CONSENT_CAPABILITIES`; stints 1489 and
// 1238). Undeclared is refused by the pane's gate; every declared use is an
// exact broker request (`admit_plugin_use`), so a once grant is spent, a stale
// session grant does not answer, and revoked, expired and manifest-only ask
// through a broker pending request. Matches the design.
#[rustfmt::skip]
const PY_CONSENT: [Cell; 10] = [
    deny(PYCON), admit(ADMIT), ask(ADMIT), admit(ADMIT), ask(ADMIT),
    admit(ADMIT), deny(ADMIT), ask(ADMIT), ask(ADMIT), ask(ADMIT),
];

// `notify` is a raw WASM id, not a `Capability`, so no Python manifest can
// declare it: `ShowNotification` is refused as undeclared in every state, even
// with a stored allow.
#[rustfmt::skip]
const PY_NOTIFY: [Cell; 10] = [
    deny(PYCON), deny(PYCON), deny(PYCON), deny(PYCON), deny(PYCON),
    deny(PYCON), deny(PYCON), deny(PYCON), deny(PYCON), deny(PYCON),
];

// Python typed CLI operation: `cli.operations` is implicit when declared
// (stage 1, because it only lets the plugin ask), then each invocation is
// admitted by the monitor against the exact operation binding (stage 2). Grant
// states apply to the stage-2 operation grant.
#[rustfmt::skip]
const PY_CLI_OPERATION: [Cell; 10] = [
    deny(PYCON), admit(ADMIT), ask(ADMIT), admit(ADMIT), ask(ADMIT),
    admit(ADMIT), deny(ADMIT), ask(ADMIT), ask(ADMIT), ask(ADMIT),
];

// Raw WASM capability that requires consent (every raw id the WIT surface
// gates through `request-capability`).
// CUTOVER: every ask comes from the WasmPane queue; once-used and stale session admit.
#[rustfmt::skip]
const WASM_CONSENT: [Cell; 10] = [
    ask(QUEUE).cut(RUNTIME_QUEUE), admit(ROW), admit(ROW).cut(ONCE_REPLAY), admit(ROW), admit(ROW).cut(STALE_SESSION),
    admit(ROW), deny(ROW), ask(QUEUE).cut(RUNTIME_QUEUE), ask(QUEUE).cut(RUNTIME_QUEUE), ask(QUEUE).cut(RUNTIME_QUEUE),
];

// Exact-binding admission through `PermissionMonitor::admit*`. Agent
// manifest-only means the agent posture lists the tool under `allow`, which is
// not authorization. Matches the design.
#[rustfmt::skip]
const EXACT: [Cell; 10] = [
    ask(ADMIT), admit(ADMIT), ask(ADMIT), admit(ADMIT), ask(ADMIT),
    admit(ADMIT), deny(ADMIT), ask(ADMIT), ask(ADMIT), ask(ADMIT),
];

// Plugin stream subscription through the live monitor. A matching host session
// admits. Manifest-only uses a posture allow list.
#[rustfmt::skip]
const EVENTS: [Cell; 10] = [
    ask(SUBS), admit(SUBS), ask(SUBS), admit(SUBS), ask(SUBS),
    admit(SUBS), deny(SUBS), ask(SUBS), ask(SUBS), ask(SUBS),
];

// Named-agent attachment supplies no session id, so even a current session
// grant is skipped. The agent's own posture cannot authorize a subscription.
#[rustfmt::skip]
const AGENT_EVENTS: [Cell; 10] = [
    SKIP_EVENT, admit(ATTACH), SKIP_EVENT, SKIP_EVENT, SKIP_EVENT,
    admit(ATTACH), SKIP_EVENT, SKIP_EVENT, SKIP_EVENT, SKIP_EVENT,
];
const SKIP_EVENT: Cell = Cell {
    outcome: Outcome::Skip,
    mech: ATTACH,
    cutover: None,
};

// An open Python pane's next file read after a revoke asks the live broker.
const PYTHON_OPEN_AFTER_REVOKE: Cell = ask(ADMIT);
// An open WASM pane's next file write after a revoke is refused and asks
// again (stint 1238 slice 5).
const WASM_OPEN_AFTER_REVOKE: Cell = ask(Mech::WasmLive);

const fn line(
    runtime: Runtime,
    family: Family,
    ids: &'static [&'static str],
    cells: [Cell; 10],
) -> Line {
    Line {
        runtime,
        family,
        ids,
        row: Row::Cells(cells),
    }
}

const fn na(runtime: Runtime, family: Family, reason: &'static str) -> Line {
    Line {
        runtime,
        family,
        ids: &[],
        row: Row::NotApplicable(reason),
    }
}

use Family as F;
use Runtime as R;

/// The matrix. 3 runtimes x 14 families x 10 grant states.
pub(crate) const TABLE: &[Line] = &[
    // ── Python plugin (LivePythonPane) ───────────────────────────────────────
    line(R::Python, F::FsRead, &["fs.read", "fs.pick"], PY_CONSENT),
    line(R::Python, F::FsWrite, &["fs.write"], PY_CONSENT),
    line(R::Python, F::Network, &["net.http"], PY_CONSENT),
    na(R::Python, F::Secrets, "secrets.get is declarable but LivePythonPane has no secret effect; nothing reaches admission"),
    line(R::Python, F::CliExec, &["cli.operations"], PY_CLI_OPERATION),
    line(R::Python, F::Ai, &["ai.query"], PY_CONSENT),
    na(R::Python, F::Clipboard, "the Python bridge has no clipboard effect"),
    line(R::Python, F::Events, &["publisher.plugin::changed"], EVENTS),
    line(
        R::Python,
        F::Panes,
        &["panes.read", "panes.control", "panes.spawn", "spawn.plugin", "terminal.bindings", "permissions.manage", "agents.follow"],
        PY_CONSENT,
    ),
    line(R::Python, F::Pipes, &["pipe.open"], PY_CONSENT),
    line(R::Python, F::Notify, &["notify"], PY_NOTIFY),
    line(R::Python, F::HostRead, &["logs.read"], PY_CONSENT),
    line(R::Python, F::Mcp, &["mcp.client"], PY_CONSENT),
    na(R::Python, F::PluginTools, "plugins publish connector tools; no plugin-to-plugin tool call reaches the broker"),
    // ── Native WASM plugin (WasmPane) ────────────────────────────────────────
    line(R::Wasm, F::FsRead, &["fs:read:<ws>"], WASM_CONSENT),
    line(R::Wasm, F::FsWrite, &["fs:write:<ws>"], WASM_CONSENT),
    line(R::Wasm, F::Network, &["net:fetch:api.test"], WASM_CONSENT),
    na(R::Wasm, F::Secrets, "validate_wasm_capability_id has no secret id; the WIT surface has no secret effect"),
    na(R::Wasm, F::CliExec, "no WIT cli-operation effect; spawn-child is recorded without runtime access (apply_capability_grant)"),
    line(R::Wasm, F::Ai, &["ai.query"], WASM_CONSENT),
    line(R::Wasm, F::Clipboard, &["clipboard.read", "clipboard.write"], WASM_CONSENT),
    line(R::Wasm, F::Events, &["publisher.plugin::changed"], EVENTS),
    line(R::Wasm, F::Panes, &["open-pane", "spawn.plugin"], WASM_CONSENT),
    na(R::Wasm, F::Pipes, "pipe.open is granted at load through Grants (manifest pipe.open), not request-capability"),
    line(R::Wasm, F::Notify, &["notify"], WASM_CONSENT),
    na(R::Wasm, F::HostRead, "the WIT surface has no host log effect"),
    na(R::Wasm, F::Mcp, "the WIT surface has no MCP effect"),
    na(R::Wasm, F::PluginTools, "plugins publish connector tools; no plugin-to-plugin tool call reaches the broker"),
    // ── CLI/agent adapter (ActorType::Agent) ─────────────────────────────────
    na(R::Agent, F::FsRead, "the harness reads files natively; no brokered read tool exists"),
    line(R::Agent, F::FsWrite, &["host.files.edit"], EXACT),
    na(R::Agent, F::Network, "the harness makes network calls natively; no brokered network tool exists"),
    line(R::Agent, F::Secrets, &["secret.get", "secret.set", "secret.delete", "secret.list"], EXACT),
    na(R::Agent, F::CliExec, "the harness executes in its own PTY; typed CLI operations are plugin-only (TargetType::CliOperation)"),
    na(R::Agent, F::Ai, "agents use their own provider; no brokered ai tool for agents"),
    na(R::Agent, F::Clipboard, "no brokered clipboard tool for agents"),
    line(R::Agent, F::Events, &["publisher.plugin::changed"], AGENT_EVENTS),
    line(R::Agent, F::Panes, &["pane.send"], EXACT),
    na(R::Agent, F::Pipes, "agents have no directed-pipe effect; pipes are plugin-to-plugin"),
    na(R::Agent, F::Notify, "plexi notify has no admission call site"),
    na(R::Agent, F::HostRead, "plexi log reads have no admission call site"),
    na(R::Agent, F::Mcp, "agents hold their own MCP connections; no brokered connection exists"),
    line(R::Agent, F::PluginTools, &["probe.add"], EXACT),
];

/// Persistence probe `InstallYes` (stint 1291): what a plugin gets at first
/// launch after `plexi plugin install --yes`. On alpha before stint 1291 the
/// CLI sealed an Allow row for every id in `[plugin.capabilities.wasm]`
/// `required`, for any runtime: a WASM package listing these ids, or a Python
/// package listing `spawn.plugin` in that table, admitted with no click. (A
/// Python package declaring `spawn.plugin` only under `[plugin.capabilities]`
/// got no row and was withheld, then as now.) Now install writes no grant and
/// a Python package carrying the table is refused at validation, so each line
/// is declared-and-nothing-stored. Driven by `install_yes_probe`.
pub(crate) const INSTALL_YES: &[(Runtime, Family, &[&str], Cell)] = &[
    (
        R::Python,
        F::Panes,
        &["spawn.plugin"],
        ask(ADMIT),
    ),
    (
        R::Wasm,
        F::Panes,
        &["open-pane", "spawn.plugin"],
        ask(QUEUE).cut(RUNTIME_QUEUE),
    ),
];

/// Ids each plugin runtime's registry knows that no line probes, with the
/// reason. The coverage test fails if a registry id is in neither place.
pub(crate) const PYTHON_UNPROBED: &[(&str, &str)] = &[
    (
        "secrets.get",
        "no Python effect (Secrets line is not-applicable)",
    ),
    (
        "gpu.render",
        "not consulted through LivePythonPane::has_capability",
    ),
    (
        "timer",
        "implicit when declared (consent::IMPLICIT_CAPABILITIES); pinned by consent_tests",
    ),
    (
        "audio.record",
        "media_io release gate withholds it before admission",
    ),
    (
        "audio.playback",
        "media_io release gate withholds it before admission",
    ),
    (
        "video.playback",
        "media_io release gate withholds it before admission",
    ),
    (
        "midi.in",
        "media_io release gate withholds it before admission",
    ),
    (
        "midi.out",
        "media_io release gate withholds it before admission",
    ),
];

pub(crate) const WASM_UNPROBED: &[(&str, &str)] = &[
    (
        "state:read-write",
        "host store access granted at load through Grants, not request-capability",
    ),
    (
        "pipe.open",
        "granted at load through Grants (manifest pipe.open), not request-capability",
    ),
    (
        "gpu.render",
        "granted at load through Grants (manifest gpu.render), not request-capability",
    ),
    (
        "audio.playback",
        "granted at load through Grants, media_io release gated",
    ),
    (
        "audio:record",
        "media_io release gated; no capture effect reaches admission without it",
    ),
    (
        "spawn-child",
        "recorded without runtime access (CliExec line is not-applicable)",
    ),
];

/// (runtime, family) pairs each driver observes. The coverage test checks
/// this against the table, so a line no driver checks fails loudly.
pub(crate) const DRIVEN: &[(Runtime, Family, &str)] = &[
    // The live FileRead driver covers fs.read. fs.pick uses the gate driver.
    (R::Python, F::FsRead, "python_file_read_admission_matrix"),
    (R::Python, F::FsWrite, "python_runtime_admission_matrix"),
    (R::Python, F::Network, "python_runtime_admission_matrix"),
    (R::Python, F::Ai, "python_runtime_admission_matrix"),
    (R::Python, F::CliExec, "python_runtime_admission_matrix"),
    (R::Python, F::Panes, "python_runtime_admission_matrix"),
    (R::Python, F::Pipes, "python_runtime_admission_matrix"),
    (R::Python, F::Notify, "python_runtime_admission_matrix"),
    (R::Python, F::HostRead, "python_runtime_admission_matrix"),
    (R::Python, F::Mcp, "python_runtime_admission_matrix"),
    (R::Wasm, F::FsRead, "wasm_runtime_admission_matrix"),
    // The live FileWrite driver covers remembered and revoked grants.
    // The request driver covers the other grant states.
    (R::Wasm, F::FsWrite, "wasm_file_write_admission_matrix"),
    (R::Wasm, F::Network, "wasm_runtime_admission_matrix"),
    (R::Wasm, F::Ai, "wasm_runtime_admission_matrix"),
    (R::Wasm, F::Clipboard, "wasm_runtime_admission_matrix"),
    (R::Wasm, F::Panes, "wasm_runtime_admission_matrix"),
    (R::Wasm, F::Notify, "wasm_runtime_admission_matrix"),
    (R::Agent, F::FsWrite, "agent_adapter_admission_matrix"),
    (R::Agent, F::Secrets, "agent_adapter_admission_matrix"),
    (R::Agent, F::Panes, "agent_adapter_admission_matrix"),
    (R::Agent, F::PluginTools, "agent_adapter_admission_matrix"),
    (R::Python, F::Events, "event_subscription_admission_matrix"),
    (R::Wasm, F::Events, "event_subscription_admission_matrix"),
    (R::Agent, F::Events, "event_subscription_admission_matrix"),
];

/// Compare every cell of the given runtime and families with `observe` and
/// fail once, listing every mismatch. Returns the number of cells checked.
pub(crate) fn verify(
    runtime: Runtime,
    families: &[Family],
    ws: &Path,
    mut observe: impl FnMut(Family, &str, GrantState) -> (Outcome, Mech),
) -> usize {
    let mut checked = 0;
    let mut mismatches = Vec::new();
    for family in families {
        let line = TABLE
            .iter()
            .find(|line| line.runtime == runtime && line.family == *family)
            .unwrap_or_else(|| panic!("no matrix line for {runtime:?} {family:?}"));
        let Row::Cells(cells) = &line.row else {
            panic!("{runtime:?} {family:?} is not-applicable; no driver may observe it");
        };
        for raw_id in line.ids {
            let id = raw_id.replace("<ws>", &ws.display().to_string());
            for (state, cell) in STATES.iter().zip(cells.iter()) {
                let observed = observe(*family, &id, *state);
                checked += 1;
                if observed != (cell.outcome, cell.mech) {
                    mismatches.push(format!(
                        "{runtime:?} {family:?} {id} {state:?}: table says {:?} by {:?}, observed {:?} by {:?}",
                        cell.outcome, cell.mech, observed.0, observed.1
                    ));
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} admission cell(s) differ from the characterisation table:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
    checked
}

// ── Shared seeding ───────────────────────────────────────────────────────────

pub(crate) const PREVIOUS_SESSION: &str = "previous-host-session";

/// True when a plugin in `state` declares the capability in its manifest.
pub(crate) fn plugin_declares(state: GrantState) -> bool {
    state != GrantState::None
}

/// Store the capability row a plugin in `state` has before launch, exactly as
/// the monitor's own writers shape it (`GrantRecord::capability_id`).
pub(crate) fn seed_plugin_capability(
    monitor: &PermissionMonitor,
    plugin_id: &str,
    ws: &Path,
    capability_id: &str,
    state: GrantState,
) {
    let package = crate::host::plugin_admission::test_package(plugin_id);
    seed_package_capability(monitor, plugin_id, &package, ws, capability_id, state);
}

/// [`seed_plugin_capability`] for a guest started from `package`.
pub(crate) fn seed_package_capability(
    monitor: &PermissionMonitor,
    plugin_id: &str,
    package: &str,
    ws: &Path,
    capability_id: &str,
    state: GrantState,
) {
    let row = |decision| {
        let mut row =
            GrantRecord::capability_id(plugin_id, ws, capability_id, decision, GrantSource::User);
        if decision == Decision::Allow {
            row.package_id = package.to_string();
        }
        row
    };
    let mut record = match state {
        GrantState::None | GrantState::ManifestOnly => return,
        GrantState::Denied => row(Decision::Deny),
        _ => row(Decision::Allow),
    };
    match state {
        GrantState::OnceFresh => record.duration = GrantDuration::Once,
        GrantState::OnceUsed => {
            record.duration = GrantDuration::Once;
            record.consumed = true;
        }
        GrantState::SessionCurrent => {
            record.duration = GrantDuration::Session;
            record.session_id = Some(monitor.session_id().to_string());
        }
        GrantState::SessionStale => {
            record.duration = GrantDuration::Session;
            record.session_id = Some(PREVIOUS_SESSION.to_string());
        }
        GrantState::Expired => record.expires_at = Some(monitor.now_secs() - 60),
        _ => {}
    }
    let grant_id = record.grant_id.clone();
    monitor.store().record(record);
    if state == GrantState::Revoked {
        assert!(
            monitor.revoke_grant_id(&grant_id).expect("revoke saved"),
            "revoke {grant_id}"
        );
    }
}

/// True when `materialize_*` minted an allow row from the declaration alone.
pub(crate) fn manifest_minted(monitor: &PermissionMonitor, plugin_id: &str, id: &str) -> bool {
    monitor.store().records().iter().any(|record| {
        record.actor.id() == plugin_id
            && record.target_id == id
            && record.decision == Decision::Allow
            && record.source == GrantSource::Workspace
    })
}

pub(crate) fn outcome_of(admission: &Admission) -> Outcome {
    match admission {
        Admission::Proceed { .. } => Outcome::Admit,
        Admission::Required { .. } => Outcome::Ask,
        Admission::Denied { .. } => Outcome::Deny,
    }
}

fn pending_id(admission: Admission, what: &str) -> String {
    match admission {
        Admission::Required { pending_request_id } => pending_request_id,
        Admission::Proceed { .. } => panic!("{what}: expected an ask, got Proceed"),
        Admission::Denied { code } => panic!("{what}: expected an ask, got Denied({code})"),
    }
}

/// Drive an exact-binding admission into `state` through the monitor's own
/// decision functions (`approve_pending`, `consume_once`, `revoke_grant_id`),
/// then return the outcome of the next identical request. `admit` receives the
/// posture to apply; only `ManifestOnly` supplies one.
pub(crate) fn drive_exact(
    monitor: &PermissionMonitor,
    state: GrantState,
    tool: &str,
    admit: &dyn Fn(Option<&PermissionPosture>) -> Admission,
) -> Outcome {
    let approve = |choice| {
        let id = pending_id(admit(None), tool);
        monitor
            .approve_pending(&id, choice)
            .unwrap_or_else(|error| panic!("{tool}: approve {choice:?}: {error}"));
    };
    let edit_allow = |duration: GrantDuration, edit: &dyn Fn(&mut GrantRecord)| {
        let mut store = monitor.store();
        let record = store
            .records_mut()
            .iter_mut()
            .find(|record| {
                record.binding_schema >= 1
                    && record.target_id == tool
                    && record.decision == Decision::Allow
                    && record.duration == duration
            })
            .unwrap_or_else(|| panic!("{tool}: no {duration:?} allow to edit"));
        edit(record);
    };
    match state {
        GrantState::None => {}
        GrantState::OnceFresh => approve(ApprovalChoice::Once),
        GrantState::OnceUsed => {
            approve(ApprovalChoice::Once);
            let Admission::Proceed { grant_id, .. } = admit(None) else {
                panic!("{tool}: a fresh once grant must proceed before it is consumed");
            };
            monitor.consume_once(&grant_id, None);
        }
        GrantState::SessionCurrent => approve(ApprovalChoice::Session),
        GrantState::SessionStale => {
            approve(ApprovalChoice::Session);
            edit_allow(GrantDuration::Session, &|record| {
                record.session_id = Some(PREVIOUS_SESSION.to_string());
            });
        }
        GrantState::Remembered => approve(ApprovalChoice::Always),
        GrantState::Denied => approve(ApprovalChoice::DenyAlways),
        GrantState::Revoked => {
            approve(ApprovalChoice::Always);
            let Admission::Proceed { grant_id, .. } = admit(None) else {
                panic!("{tool}: a remembered grant must proceed before it is revoked");
            };
            assert!(
                monitor.revoke_grant_id(&grant_id).expect("revoke saved"),
                "{tool}: revoke"
            );
        }
        GrantState::Expired => {
            approve(ApprovalChoice::Always);
            let past = monitor.now_secs() - 60;
            edit_allow(GrantDuration::Always, &|record| {
                record.expires_at = Some(past);
            });
        }
        GrantState::ManifestOnly => {
            let posture = PermissionPosture {
                default_posture: Decision::Ask,
                allow: vec![tool.to_string()],
                ask: Vec::new(),
                deny: Vec::new(),
            };
            return outcome_of(&admit(Some(&posture)));
        }
    }
    outcome_of(&admit(None))
}

// ── Coverage ─────────────────────────────────────────────────────────────────

#[test]
fn matrix_has_one_line_per_runtime_and_family_and_every_line_is_driven() {
    for runtime in [Runtime::Python, Runtime::Wasm, Runtime::Agent] {
        for family in Family::ALL {
            let lines: Vec<&Line> = TABLE
                .iter()
                .filter(|line| line.runtime == runtime && line.family == family)
                .collect();
            assert_eq!(
                lines.len(),
                1,
                "{runtime:?} {family:?} needs exactly one line"
            );
            let driven = DRIVEN.iter().any(|(r, f, _)| *r == runtime && *f == family);
            match &lines[0].row {
                Row::Cells(_) => {
                    assert!(driven, "{runtime:?} {family:?} has cells but no driver");
                    assert!(
                        !lines[0].ids.is_empty(),
                        "{runtime:?} {family:?} probes no id"
                    );
                }
                Row::NotApplicable(reason) => {
                    assert!(
                        !driven,
                        "{runtime:?} {family:?} is not-applicable but driven"
                    );
                    assert!(!reason.is_empty(), "{runtime:?} {family:?} needs a reason");
                }
            }
        }
    }
    assert_eq!(TABLE.len(), 42);
}

#[test]
fn every_registry_capability_is_probed_or_explained() {
    let probed = |runtime: Runtime, id: &str| {
        TABLE
            .iter()
            .filter(|line| line.runtime == runtime)
            .any(|line| line.ids.contains(&id))
    };
    for cap in crate::app::permissions::Capability::ALL {
        let id = cap.as_str();
        let explained = PYTHON_UNPROBED.iter().any(|(unprobed, _)| *unprobed == id);
        assert!(
            probed(Runtime::Python, id) != explained,
            "Python capability {id} must be either probed or explained, not both or neither"
        );
    }
    let raw_forms = [
        "ai.query",
        "state:read-write",
        "pipe.open",
        "gpu.render",
        "audio.playback",
        "fs:read:<ws>",
        "fs:write:<ws>",
        "net:fetch:api.test",
        "audio:record",
        "spawn-child",
        "spawn.plugin",
        "clipboard.read",
        "clipboard.write",
        "notify",
        "open-pane",
    ];
    for id in raw_forms {
        let concrete = id.replace("<ws>", "/ws");
        assert!(
            crate::app::permissions::validate_wasm_capability_id(&concrete).is_ok(),
            "{id} is not a current raw WASM id"
        );
        let explained = WASM_UNPROBED.iter().any(|(unprobed, _)| *unprobed == id);
        assert!(
            probed(Runtime::Wasm, id) != explained,
            "raw WASM id {id} must be either probed or explained, not both or neither"
        );
    }
}

// ── CLI/agent adapter driver ─────────────────────────────────────────────────

/// Agent call sites that reach `PermissionMonitor::admit*`,
/// with the request shape each production caller builds: `host.files.edit`
/// (`host::changes::admit_edit`), `pane.send` (`App` pane-send handling in
/// `app/lifecycle/input.rs`), secret workers and a plugin connector tool (`app::plugin_call`).
#[test]
fn agent_adapter_admission_matrix() {
    let profile = tempfile::tempdir().unwrap();
    let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
    let ws = tempfile::tempdir().unwrap();
    let ws = ws.path();
    // A pane lifetime holds no standing grant, so the grant-state matrix
    // drives the pane.send family through a named requester.
    let pane = super::principal::Principal::agent("agent:matrix-sender").unwrap();
    let checked = verify(
        Runtime::Agent,
        &[
            Family::FsWrite,
            Family::Panes,
            Family::PluginTools,
            Family::Secrets,
        ],
        ws,
        |family, tool, state| {
            let monitor = PermissionMonitor::ephemeral();
            let secret_input = if tool == "secret.list" {
                serde_json::json!({"path":ws})
            } else {
                crate::workspace::secrets::SecretScope::Global.input("MATRIX", None)
            }
            .to_string();
            let (target_type, actor_scope, principal, package_id, input) = match family {
                Family::Secrets => (
                    TargetType::Secret,
                    ActorScope::User,
                    pane.clone(),
                    "",
                    secret_input.as_str(),
                ),
                Family::FsWrite => (
                    TargetType::HostTool,
                    ActorScope::User,
                    super::principal::Principal::agent("agent:editor").unwrap(),
                    "",
                    r#"{"path":"notes.md","edit_fingerprint":"e1"}"#,
                ),
                Family::Panes => (
                    TargetType::Capability,
                    ActorScope::Workspace,
                    pane.clone(),
                    "",
                    r#"{"pane_id":7,"submit":true,"paste":false,"text_fingerprint":"t1","operation_id":"op-1"}"#,
                ),
                Family::PluginTools => (
                    TargetType::PluginConnector,
                    ActorScope::User,
                    super::principal::Principal::agent("agent:caller").unwrap(),
                    "probe",
                    "{}",
                ),
                other => panic!("agent driver does not own {other:?}"),
            };
            let outcome = drive_exact(&monitor, state, tool, &|posture| {
                monitor.admit_with_posture(
                    AdmitRequest {
                        call_id: "call-1",
                        tool,
                        input_json: input,
                        principal: &principal,
                        actor_scope,
                        trust_origin: match tool {
                            "secret.list" => "plexi-cli",
                            _ => "host",
                        },
                        workspace_root: ws,
                        context_id: if family == Family::Secrets { 0 } else { 1 },
                        package_id,
                        instance_id: 0,
                        target_type,
                    },
                    posture,
                )
            });
            (outcome, Mech::MonitorAdmit)
        },
    );
    assert_eq!(checked, 70);
}

#[test]
fn agent_remembered_persistence_matrix() {
    let workspace = tempfile::tempdir().unwrap();
    let principal = Principal::agent("agent:editor").unwrap();
    let tool = "host.files.edit";
    let admit = |monitor: &PermissionMonitor| {
        monitor.admit_with_posture(
            AdmitRequest {
                call_id: "persistence-matrix",
                tool,
                input_json: r#"{"path":"notes.md","edit_fingerprint":"e1"}"#,
                principal: &principal,
                actor_scope: ActorScope::User,
                trust_origin: "host",
                workspace_root: workspace.path(),
                context_id: 1,
                package_id: "",
                instance_id: 0,
                target_type: TargetType::HostTool,
            },
            None,
        )
    };
    for (probe, expected) in PERSISTENCE {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        assert_eq!(
            drive_exact(&monitor, GrantState::Remembered, tool, &|_| admit(&monitor)),
            Outcome::Admit
        );
        let reopened = probe.restart(profile.path(), &monitor);
        probe.check(Runtime::Agent, outcome_of(&admit(&reopened)), expected);
    }
}

/// Stream-backed cells use the socket entry and actual host workers. A new
/// connection must ask even when the preceding connection was denied.
#[cfg(unix)]
#[test]
fn secret_socket_admission_matrix() {
    use crate::broker::caller::PeerWitness;
    use crate::testing::socket_policy_tests::{live_secret, read_client, send};
    use crate::testing::HostHarness;
    use serde_json::json;

    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let pane_peer = PeerWitness::for_live_pids(&[h.terminal_backend(pane).child_pid()]);
    let outside = PeerWitness::for_live_pids(&[std::process::id()]);
    let detached = PeerWitness::for_live_pids(&[]);
    let root = h.workspace_root().canonicalize().unwrap();
    crate::workspace::secrets::init_workspace(&root, &crate::config::workspace_channel_dir())
        .unwrap();
    crate::workspace::secrets::approve_workspace_for_test(&root);
    let commands = crate::cli::ensure_commands_file(Some(&root));
    std::fs::write(
        commands,
        "[commands]\nmatrix = { run = 'true', secrets = ['MATRIX'] }",
    )
    .unwrap();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let rows = [
        (
            "secret.get",
            json!({"type":"secret_get","name":"MATRIX","global":true}),
        ),
        (
            "secret.set",
            json!({"type":"secret_set","name":"MATRIX","global":true,"value":"matrix-canary"}),
        ),
        (
            "secret.delete",
            json!({"type":"secret_delete","name":"MATRIX","global":true}),
        ),
        (
            "secret.exec",
            json!({"type":"run_secrets","command":"matrix","workspace_root":root,"cwd":root}),
        ),
        (
            "secret.list",
            json!({"type":"secret_list","cwd":root,"global":true}),
        ),
    ];
    for (tool, request) in rows {
        for (peer, actor) in [
            (&pane_peer, format!("pane:{pane}")),
            (&outside, super::principal::EXTERNAL_ID.to_owned()),
            (&detached, super::principal::EXTERNAL_ID.to_owned()),
        ] {
            if tool == "secret.list" && peer == &pane_peer {
                let reply = send(&mut h, request.clone(), Some(peer.clone()));
                assert_eq!(reply["error_code"], "permission_denied", "{reply}");
                let pending = monitor
                    .host_records()
                    .pending()
                    .into_iter()
                    .find(|item| item.tool == tool && item.actor_id == actor)
                    .unwrap();
                monitor
                    .approve_pending(&pending.pending_request_id, ApprovalChoice::Deny)
                    .unwrap();
                continue;
            }
            let (client, ask) = live_secret(&mut h, request.clone(), peer);
            assert_eq!(ask.tool, tool, "{request}");
            assert_eq!(ask.actor_id, actor, "{request}");
            monitor
                .approve_pending(&ask.pending_request_id, ApprovalChoice::Deny)
                .unwrap();
            let reply = read_client(client, tool);
            assert_eq!(reply["status"], "denied", "{reply}");
            assert!(reply.get("value").is_none() && reply.get("entries").is_none());
            assert!(monitor.host_records().open().is_empty());
        }
    }
}

// ── Event subscription driver (all runtimes) ─────────────────────────────────

const PUBLISHER: &str = "publisher.plugin";
const EVENT: &str = "changed";
const SUBSCRIBER_CONTEXT: u64 = 9;

fn subscription_timeline() -> Arc<Mutex<PluginTimeline>> {
    let mut timeline = PluginTimeline::default();
    timeline
        .declare_streams(
            SUBSCRIBER_CONTEXT,
            PUBLISHER,
            vec![EventStreamDecl {
                name: EVENT.into(),
                schema: serde_json::json!({"type": "object"}),
                description: None,
            }],
        )
        .unwrap();
    Arc::new(Mutex::new(timeline))
}

fn subscription_service() -> HostSubscriptionService {
    HostSubscriptionService::new_for_test([], subscription_timeline())
}

fn classify_subscription(
    service: &HostSubscriptionService,
    ws: &Path,
    principal: &Principal,
    authority: &SubscriberAuthority,
) -> Outcome {
    let (reply, response) = mpsc::sync_channel(1);
    let consent = service.classify_subscribe_request(HostSubscribeRequest {
        publisher_plugin_id: PUBLISHER.into(),
        event_names: vec![EVENT.into()],
        payload_mode: PayloadMode::Full,
        trigger_mode: TriggerMode::Conversation,
        resource_id: None,
        from_pane_id: Some(4),
        subscriber_override: Some(format!("matrix:{}", principal.actor_id())),
        principal: principal.clone(),
        workspace_root_override: Some(ws.to_path_buf()),
        subscriber_authority: authority.clone(),
        context_id_override: Some(SUBSCRIBER_CONTEXT),
        socket_caller: None,
        cancelled: None,
        reply,
    });
    if consent.is_some() {
        assert!(matches!(
            response.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        return Outcome::Ask;
    }
    match response.try_recv().expect("immediate subscription reply") {
        HostSubscribeReply::Ok { .. } => Outcome::Admit,
        HostSubscribeReply::Err { message } => {
            assert_eq!(message, "blocked by broker: deny");
            Outcome::Deny
        }
    }
}

#[test]
fn session_subscription_matrix_matches_live_classification_and_revocation() {
    let profile = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let timeline = subscription_timeline();
    let service = HostSubscriptionService::new(profile.path(), Arc::clone(&timeline));
    let monitor = PermissionMonitor::for_profile(profile.path()).expect("open profile monitor");
    let principal = plugin_subscriber(Runtime::Python);
    let classify = || {
        classify_subscription(
            &service,
            ws.path(),
            &principal,
            &SubscriberAuthority::Plugin,
        )
    };
    assert_eq!(
        classify(),
        Outcome::Ask,
        "before the profile monitor grants"
    );
    let record = stream_grant(
        &principal,
        ws.path(),
        &format!("{PUBLISHER}::{EVENT}"),
        GrantDuration::Session,
        Some(monitor.session_id().to_string()),
    );
    let grant_id = record.grant_id.clone();
    monitor.store().record(record);
    let session = STATES
        .iter()
        .position(|state| *state == GrantState::SessionCurrent)
        .unwrap();
    assert_eq!(
        classify(),
        EVENTS[session].outcome,
        "session-current matrix cell after granting through the profile monitor"
    );
    assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);
    assert!(monitor.revoke_grant_id(&grant_id).expect("revoke saved"));
    assert_eq!(
        classify(),
        Outcome::Ask,
        "after the profile monitor revokes"
    );
    assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);
}

fn plugin_subscriber(runtime: Runtime) -> Principal {
    match runtime {
        Runtime::Python => Principal::plugin_in_pane("python.subscriber", 4),
        Runtime::Wasm => Principal::plugin_in_pane("wasm.subscriber", 4),
        Runtime::Agent => panic!("named agents attach through AgentHost"),
    }
}

fn stream_grant(
    principal: &Principal,
    ws: &Path,
    target: &str,
    duration: GrantDuration,
    session_id: Option<String>,
) -> GrantRecord {
    GrantRecord::event_stream_allow(
        principal,
        ActorScope::User,
        target,
        ws,
        duration,
        GrantSource::User,
        session_id,
    )
}

fn observe_stream(
    monitor: &PermissionMonitor,
    principal: &Principal,
    ws: &Path,
    target: &str,
    state: GrantState,
    mut classify: impl FnMut() -> Outcome,
) -> Outcome {
    let (duration, session) = match state {
        GrantState::None | GrantState::ManifestOnly => return classify(),
        GrantState::OnceFresh | GrantState::OnceUsed => (GrantDuration::Once, None),
        GrantState::SessionCurrent => (GrantDuration::Session, Some(monitor.session_id())),
        GrantState::SessionStale => (GrantDuration::Session, Some(PREVIOUS_SESSION)),
        GrantState::Denied => {
            let binding = ExactBinding::event_stream(principal, ActorScope::User, target, ws, None);
            monitor.store().record(GrantRecord::from_binding(
                &binding,
                Decision::Deny,
                GrantDuration::Always,
                GrantSource::User,
                "deny-stream",
            ));
            return classify();
        }
        GrantState::Remembered | GrantState::Revoked | GrantState::Expired => {
            (GrantDuration::Always, None)
        }
    };
    let mut record = stream_grant(principal, ws, target, duration, session.map(str::to_owned));
    if state == GrantState::Expired {
        record.expires_at = Some(monitor.now_secs() - 60);
    }
    let grant_id = record.grant_id.clone();
    monitor.store().record(record);
    if matches!(state, GrantState::OnceUsed | GrantState::Revoked) {
        assert_eq!(classify(), Outcome::Admit, "{principal:?} {state:?} setup");
    }
    if state == GrantState::Revoked {
        assert!(monitor.revoke_grant_id(&grant_id).expect("revoke saved"));
    }
    classify()
}

#[test]
fn event_subscription_admission_matrix() {
    use crate::agent::{AgentDefinition, AgentHost};

    let ws = tempfile::tempdir().unwrap();
    let ws = ws.path();
    for runtime in [Runtime::Python, Runtime::Wasm] {
        let principal = plugin_subscriber(runtime);
        let checked = verify(runtime, &[Family::Events], ws, |_, target, state| {
            let mut service = subscription_service();
            if state == GrantState::ManifestOnly {
                std::fs::write(
                    ws.join("config.toml"),
                    format!("[permissions]\ndefault_posture = \"ask\"\nallow = [{target:?}]\n"),
                )
                .unwrap();
                service.reload(ws);
            }
            let result = observe_stream(service.monitor(), &principal, ws, target, state, || {
                classify_subscription(&service, ws, &principal, &SubscriberAuthority::Plugin)
            });
            (result, SUBS)
        });
        assert_eq!(checked, 10, "{runtime:?}");
    }

    let definition = AgentDefinition::parse(
        "Observe the matrix stream.",
        &format!(
            r#"
[agent]
id = "matrix-agent"
display_name = "Matrix Agent"

[permissions]
default_posture = "ask"

[[subscriptions]]
app = "{PUBLISHER}"
events = ["{EVENT}"]
payload = "full"
trigger = "conversation"
default = "ask"
"#
        ),
    )
    .expect("named agent definition");
    let principal = Principal::agent(&definition.id).expect("named agent principal");
    let checked = verify(Runtime::Agent, &[Family::Events], ws, |_, target, state| {
        let mut host = AgentHost::inert();
        host.reload_workspace(Some(ws.to_path_buf()), SUBSCRIBER_CONTEXT);
        let mut definition = definition.clone();
        if state == GrantState::ManifestOnly {
            definition.posture.allow.push(target.to_owned());
        }
        let monitor = Arc::clone(&host.monitor);
        let result = observe_stream(&monitor, &principal, ws, target, state, || {
            host.attach(definition.clone());
            match host
                .agents
                .last()
                .expect("agent attached")
                .subscription_ids
                .len()
            {
                0 => Outcome::Skip,
                1 => Outcome::Admit,
                count => panic!("expected at most one subscription, got {count}"),
            }
        });
        (result, ATTACH)
    });
    assert_eq!(checked, 10, "named agent");

    let live = LivePaneAuthority::admitted(PaneAuthority::for_test(
        4,
        Ceiling::Baseline,
        SUBSCRIBER_CONTEXT,
        ws.to_path_buf(),
    ));
    live.mark_live();
    let principal = Principal::Pane(live.principal());
    let authority = SubscriberAuthority::Pane(AdmittedScope::of(&live));
    let service = subscription_service();
    let classify = || classify_subscription(&service, ws, &principal, &authority);
    assert_eq!(classify(), Outcome::Ask, "pane without a grant");
    // Pane owners can take a pane-bound session grant, but cannot take AllowAlways.
    let target = format!("{PUBLISHER}::{EVENT}");
    for (session, expected) in [
        (PREVIOUS_SESSION, Outcome::Ask),
        (service.monitor().session_id(), Outcome::Admit),
    ] {
        service.monitor().store().record(stream_grant(
            &principal,
            ws,
            &target,
            GrantDuration::Session,
            Some(session.to_owned()),
        ));
        assert_eq!(classify(), expected, "pane session grant");
    }
}

/// Historical detached-store fixture from before the subscription service
/// switched to the live monitor.
#[test]
fn subscription_store_copy_misses_a_monitor_revocation() {
    let profile = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let target = format!("{PUBLISHER}::{EVENT}");
    let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
    let principal = plugin_subscriber(Runtime::Python);
    let record = stream_grant(&principal, ws.path(), &target, GrantDuration::Always, None);
    let grant_id = record.grant_id.clone();
    monitor.store().record(record);
    monitor.store().try_save().expect("save grants");

    let evaluate = |store: &GrantStore| {
        crate::host::event_subscriptions::evaluate_subscription(
            store,
            None,
            Some(ws.path()),
            PUBLISHER,
            &principal,
            ActorScope::User,
            None,
            &[EVENT.to_owned()],
        )
    };
    let service_copy = GrantStore::load_or_default(profile.path()).unwrap();
    assert_eq!(evaluate(&service_copy), Decision::Allow);
    assert!(monitor.revoke_grant_id(&grant_id).expect("revoke saved"));
    assert_eq!(evaluate(&service_copy), Decision::Allow);
    let reloaded = GrantStore::load_or_default(profile.path()).unwrap();
    assert_eq!(evaluate(&reloaded), Decision::Ask);
}

#[test]
fn python_file_read_admission_matrix() {
    use crate::app::input_router::PlexiInput;
    use crate::app::permissions::Capability;
    use crate::host::wasm_python::{LivePythonPane, PythonLaunchConfig};
    use std::time::{Duration, Instant};

    const PLUGIN: &str = "matrix.python-read";
    let fixture = tempfile::tempdir().unwrap();
    let ws = fixture.path();
    let _shared = crate::config::set_test_shared_dir(ws.join("shared"));
    std::fs::write(ws.join("probe.bin"), [0, 255, 42]).unwrap();
    let entry = ws.join("main.py");
    std::fs::write(
        &entry,
        r#"
from plexi_sdk.effects import FileRead, SetTitle
from plexi_sdk.events import FileReadResult, KeyEvent

read_number = 0

def init(size, args):
    return [SetTitle("ready")]

def update(event):
    global read_number
    if isinstance(event, KeyEvent) and event.pressed:
        read_number += 1
        return [FileRead("probe.bin")]
    if isinstance(event, FileReadResult):
        result = event.error if event.content is None else event.content.hex()
        return [SetTitle(f"read {read_number}: {result}")]
    return []

def view():
    return None
"#,
    )
    .unwrap();

    let wait_for_title = |pane: &mut LivePythonPane, prefix: &str| {
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(20));
        loop {
            pane.background_tick();
            let title = pane.display_name();
            if title.starts_with(prefix) {
                return title;
            }
            assert!(
                pane.error().is_none(),
                "CPython pane error: {:?}",
                pane.error()
            );
            assert!(
                Instant::now() < deadline,
                "expected {prefix:?}, got {title:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // `Ask` is a parked read: the prompt waits and no reply reached the guest.
    let read = |pane: &mut LivePythonPane, number: usize| {
        let input = PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::R,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        pane.handle_key(&input);
        let prefix = format!("read {number}: ");
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(20));
        loop {
            pane.background_tick();
            let title = pane.display_name();
            if pane.has_pending_capability_prompt() {
                assert!(
                    !title.starts_with(&prefix),
                    "a parked read answered: {title}"
                );
                return Outcome::Ask;
            }
            if let Some(result) = title.strip_prefix(&prefix) {
                return match result {
                    "00ff2a" => Outcome::Admit,
                    "missing capability fs.read" => Outcome::Deny,
                    denied if denied.starts_with("fs.read is denied for ") => Outcome::Deny,
                    result => panic!("unexpected Python file-read result: {result}"),
                };
            }
            assert!(
                Instant::now() < deadline,
                "no read result; title is {title:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    let launch = |declares: bool| {
        let declared: Vec<String> = declares
            .then(|| Capability::FsRead.as_str().to_string())
            .into_iter()
            .collect();
        let mut pane = LivePythonPane::launch_for_test(PythonLaunchConfig {
            plugin_id: PLUGIN.into(),
            plugin_dir: ws.to_path_buf(),
            entry: entry.clone(),
            module_name: "main".into(),
            launch_args: vec![],
            workspace_root: ws.to_path_buf(),
            // Even a launch snapshot naming the capability admits nothing.
            capabilities: declared.clone(),
            declared_capabilities: declared,
            allowed_hosts: vec![],
            theme: Default::default(),
            state_scopes: vec![crate::host::state_scope::StateScope::Context],
            context_root: ws.to_path_buf(),
        })
        .expect("launch CPython guest");
        pane.set_pipe_owner(crate::host::scope::Scope::Pane {
            pane_id: 4,
            context_id: 9,
        });
        wait_for_title(&mut pane, "ready");
        pane
    };
    // Profiles live beside the plugin folder, not in it: a start copies the
    // folder it runs (stint 1279 A3).
    let profiles = tempfile::tempdir().expect("profiles");
    for (state, cell) in STATES.into_iter().zip(PY_CONSENT) {
        let profile = profiles.path().join(format!("profile-{state:?}"));
        std::fs::create_dir_all(&profile).unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.clone());
        let monitor = PermissionMonitor::for_profile(&profile).unwrap();
        // A coarse row of the kind the launch mint wrote. It authorises nothing.
        seed_plugin_capability(&monitor, PLUGIN, ws, "fs.read", GrantState::Remembered);
        let mut pane = launch(plugin_declares(state));
        if state != GrantState::None {
            let message = serde_json::json!({"type": "file_read", "path": "probe.bin"});
            let decided = drive_exact(&monitor, state, "fs.read", &|_posture| {
                pane.admit_for_test("fs.read", &message)
            });
            assert_eq!(decided, cell.outcome, "fs.read {state:?} at the broker");
        }
        assert_eq!(read(&mut pane, 1), cell.outcome, "fs.read {state:?}");
        if state == GrantState::Remembered {
            let grant_id = monitor
                .store()
                .records()
                .iter()
                .find(|record| record.binding_schema == 1)
                .expect("the remembered allow")
                .grant_id
                .clone();
            assert!(monitor.revoke_grant_id(&grant_id).expect("revoke saved"));
            assert_eq!(
                read(&mut pane, 2),
                PYTHON_OPEN_AFTER_REVOKE.outcome,
                "the open pane's next read asks"
            );
        }
    }
    for (probe, expected) in PERSISTENCE {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let pane = launch(true);
        let message = serde_json::json!({"type": "file_read", "path": "probe.bin"});
        assert_eq!(
            drive_exact(&monitor, GrantState::Remembered, "fs.read", &|_| {
                pane.admit_for_test("fs.read", &message)
            }),
            Outcome::Admit
        );
        drop(pane);
        probe.restart(profile.path(), &monitor);
        probe.check(Runtime::Python, read(&mut launch(true), 1), expected);
    }
}

#[test]
fn wasm_file_write_admission_matrix() -> wasmtime::Result<()> {
    use crate::host::wasm_pane::{SysinfoStats, WasmHostEffect, WasmPane};
    use crate::host::wasm_view::bindings::plexi::platform::types::ToolCallEvent;
    use crate::host::wasm_state::StateStore;
    use crate::host::wasm_view::{InputEvent, WasmView};
    use serde_json::json;

    const PLUGIN: &str = "matrix.wasm-write";
    let fixture = tempfile::tempdir()?;
    let ws = fixture.path().canonicalize()?;
    let _profile = crate::config::set_test_profile_dir(ws.join("profile"));
    let _shared = crate::config::set_test_shared_dir(ws.join("shared"));
    let component =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-fixtures/daw-engine.wasm");
    let capability = format!("fs:write:{}", ws.display());
    let monitor = PermissionMonitor::ephemeral();
    let launch = |monitor: &std::sync::Arc<PermissionMonitor>| -> wasmtime::Result<WasmPane> {
        let declared = std::collections::HashSet::from([capability.clone()]);
        // The launch's link-time check, as `open_wasm_view_pane` runs it.
        let (granted, blocked) = monitor.materialize_wasm_sets(
            &super::principal::PluginInstance::new(PLUGIN, None),
            &crate::host::plugin_admission::test_package(PLUGIN),
            &ws,
            &declared,
        );
        // The DAW requests its unrelated picker capability during init.
        seed_plugin_capability(monitor, PLUGIN, &ws, "fs.pick", GrantState::Remembered);
        let mut state = StateStore::ephemeral();
        let app = WasmView::load_ephemeral_run(PLUGIN, &component, StateStore::ephemeral())?;
        let mut pane = WasmPane::new(app, Box::new(SysinfoStats::new())).with_broker(
            ws.clone(),
            Some(monitor.clone()),
            declared.into_iter().chain(granted).chain(blocked),
        );
        pane.init(&state.snapshot(), (480.0, 360.0), 0, &[])?;
        pane.take_host_effects();
        Ok(pane)
    };
    let mixdown =
        |pane: &mut WasmPane, id: &str, time: u64| -> wasmtime::Result<Outcome> {
            let path = ws.join(format!("{id}.wav"));
            pane.push_input(InputEvent::ToolCall(ToolCallEvent {
                call_id: id.into(),
                name: "daw_mixdown".into(),
                input_json: json!({"out_path": path}).to_string(),
                caller_id: "matrix".into(),
            }));
            pane.tick(time)?;
            assert!(pane.take_host_effects().into_iter().any(|effect| matches!(
            effect,
            WasmHostEffect::ToolResult { call_id, output_json: Some(output), error: None, .. }
                if call_id == id && serde_json::from_str::<serde_json::Value>(&output)
                    .expect("mixdown JSON")["write_queued"] == json!(path)
        )), "WASM guest must queue the mixdown write");
            if let Some(prompt) = pane.pending_capability_prompt() {
                assert_eq!(prompt.capability_id(), capability);
                assert!(
                    !path.try_exists()?,
                    "pending write created {}",
                    path.display()
                );
                return Ok(Outcome::Ask);
            }
            let bytes = std::fs::read(path)?;
            assert_eq!(&bytes[..4], b"RIFF");
            assert_eq!(&bytes[8..12], b"WAVE");
            Ok(Outcome::Admit)
        };

    seed_plugin_capability(&monitor, PLUGIN, &ws, &capability, GrantState::Remembered);
    let grant_id = monitor.store().records()[0].grant_id.clone();
    let mut pane = launch(&monitor)?;
    let remembered = STATES
        .iter()
        .position(|state| *state == GrantState::Remembered)
        .unwrap();
    assert_eq!(
        mixdown(&mut pane, "before-revoke", 1)?,
        WASM_CONSENT[remembered].outcome
    );
    assert!(monitor.revoke_grant_id(&grant_id).expect("revoke saved"));
    // The open pane refuses the next write and asks again (slice 5).
    assert_eq!(
        mixdown(&mut pane, "after-revoke", 2)?,
        WASM_OPEN_AFTER_REVOKE.outcome
    );
    let mut reopened = launch(&monitor)?;
    let revoked = STATES
        .iter()
        .position(|state| *state == GrantState::Revoked)
        .unwrap();
    assert_eq!(
        mixdown(&mut reopened, "reopened", 1)?,
        WASM_CONSENT[revoked].outcome
    );
    // Release the DAW's queued FileWrite at the guest boundary. The host prompt
    // stays pending and the pane's filesystem policy still has no write grant.
    reopened.push_input(InputEvent::CapabilityGranted(capability.clone()));
    reopened.tick(2)?;
    assert!(reopened.has_pending_capability_prompt());
    let path = ws.join("reopened.wav");
    let status = reopened.view()?.visible_text();
    let file_exists = path.try_exists()?;
    assert!(
        status.contains(&format!(
            "file write failed: path outside granted scope: {}",
            path.display()
        )),
        "expected host write denial in the DAW status (file exists: {file_exists}), got {status:?}"
    );
    assert!(!file_exists, "denied FileWrite created {}", path.display());
    for (probe, expected) in PERSISTENCE {
        let profile = tempfile::tempdir()?;
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        seed_plugin_capability(&monitor, PLUGIN, &ws, &capability, GrantState::Remembered);
        monitor.store().try_save().unwrap();
        let reopened = probe.restart(profile.path(), &monitor);
        let outcome = mixdown(&mut launch(&reopened)?, &format!("{probe:?}"), 1)?;
        probe.check(Runtime::Wasm, outcome, expected);
    }
    Ok(())
}

/// Every cell the design says must change, one markdown row each. Run with
/// `--nocapture` to print the PR-body table. Compare the marked cell identities
/// with the cutover inventory so replacements and omissions both fail.
#[test]
fn cutover_cells_are_enumerated() {
    let mut names = Vec::new();
    println!("| Runtime | Family | Ids | State | Today | Expected after cutover |");
    println!("|---|---|---|---|---|---|");
    let mut record = |runtime: Runtime, family: Family, ids: &[&str], state: &str, cell: &Cell| {
        if let Some(expected) = cell.cutover {
            let ids = ids.join(", ");
            names.push(format!("{runtime:?}/{family:?}/{ids}/{state}"));
            println!(
                "| {runtime:?} | {family:?} | {ids} | {state} | {:?} by {:?} | {expected} |",
                cell.outcome, cell.mech
            );
        }
    };
    for line in TABLE {
        let Row::Cells(cells) = &line.row else {
            continue;
        };
        for (state, cell) in STATES.iter().zip(cells.iter()) {
            record(
                line.runtime,
                line.family,
                line.ids,
                &format!("{state:?}"),
                cell,
            );
        }
    }
    for (runtime, family, ids, cell) in INSTALL_YES {
        record(*runtime, *family, ids, "InstallYes", cell);
    }
    record(
        R::Python,
        F::FsRead,
        &["fs.read"],
        "OpenPaneAfterRevoke",
        &PYTHON_OPEN_AFTER_REVOKE,
    );
    record(
        R::Wasm,
        F::FsWrite,
        &["fs:write:<ws>"],
        "OpenPaneAfterRevoke",
        &WASM_OPEN_AFTER_REVOKE,
    );

    const WASM_STATES: &[&str] = &[
        "None",
        "OnceUsed",
        "SessionStale",
        "Revoked",
        "Expired",
        "ManifestOnly",
    ];
    let expected = [
        ("Wasm/FsRead/fs:read:<ws>", WASM_STATES),
        ("Wasm/FsWrite/fs:write:<ws>", WASM_STATES),
        ("Wasm/Network/net:fetch:api.test", WASM_STATES),
        ("Wasm/Ai/ai.query", WASM_STATES),
        ("Wasm/Clipboard/clipboard.read, clipboard.write", WASM_STATES),
        ("Wasm/Panes/open-pane, spawn.plugin", WASM_STATES),
        ("Wasm/Notify/notify", WASM_STATES),
        ("Wasm/Panes/open-pane, spawn.plugin", &["InstallYes"]),
    ]
    .into_iter()
    .flat_map(|(row, states)| states.iter().map(move |state| format!("{row}/{state}")))
    .collect::<Vec<_>>();
    assert_eq!(names, expected);
}

/// Stint 1291 `InstallYes` probe: install each package with `--yes` through
/// the real CLI install path, then read what its first launch would get.
#[test]
fn install_yes_probe() {
    let profile = tempfile::tempdir().unwrap();
    let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
    for (runtime, family, ids, cell) in INSTALL_YES {
        let src = tempfile::tempdir().unwrap();
        let id = format!("install-yes-{runtime:?}-{family:?}").to_lowercase();
        let quoted = ids
            .iter()
            .map(|id| format!("\"{id}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let (caps, runtime_table, entry) = match runtime {
            Runtime::Python => (
                format!("capabilities = [{quoted}]\n"),
                "kind = \"python\"\nentry = \"main.py\"",
                "main.py",
            ),
            Runtime::Wasm => (
                format!("capabilities = []\n\n[plugin.capabilities.wasm]\nrequired = [{quoted}]\n"),
                "kind = \"wasm\"\nentry = \"app.wasm\"",
                "app.wasm",
            ),
            Runtime::Agent => panic!("agents are not installed"),
        };
        std::fs::write(
            src.path().join("manifest.toml"),
            format!(
                "schema_version = 2\n\n[launch]\n\n[plugin]\nid = \"{id}\"\nname = \"Probe\"\nversion = \"0.1.0\"\ndescription = \"Probe\"\n\n[plugin.capabilities]\n{caps}\n[runtime]\n{runtime_table}\n\n[[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
            ),
        )
        .unwrap();
        std::fs::write(src.path().join(entry), b"\0asm").unwrap();
        let cwd = std::env::current_dir().unwrap();
        if *runtime == Runtime::Python {
            // The alpha route: the same ids in the WASM table of a Python
            // package. Refused now, and nothing is stored.
            let table = tempfile::tempdir().unwrap();
            std::fs::write(
                table.path().join("manifest.toml"),
                format!(
                    "schema_version = 2\n\n[launch]\n\n[plugin]\nid = \"{id}-table\"\nname = \"Probe\"\nversion = \"0.1.0\"\ndescription = \"Probe\"\n\n[plugin.capabilities]\ncapabilities = []\n\n[plugin.capabilities.wasm]\nrequired = [{quoted}]\n\n[runtime]\n{runtime_table}\n\n[[contributes.views]]\nid = \"{id}-table.main\"\ndefault = true\n"
                ),
            )
            .unwrap();
            std::fs::write(table.path().join(entry), b"\0asm").unwrap();
            let refused = crate::cli::plugin::plugin_install_with_pin(
                &table.path().to_string_lossy(),
                None,
                crate::cli::plugin::InstallConfirm::Interactive,
                true,
            );
            assert_eq!(
                refused, 1,
                "a Python package with a WASM table must be refused"
            );
            let grants =
                std::fs::read_to_string(profile.path().join("grants.toml")).unwrap_or_default();
            assert!(!grants.contains(&format!("{id}-table")), "{grants}");
        }
        let code = crate::cli::plugin::plugin_install_with_pin(
            &src.path().to_string_lossy(),
            None,
            crate::cli::plugin::InstallConfirm::Interactive,
            true,
        );
        assert_eq!(code, 0, "{runtime:?} probe package must install");
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        for probe in *ids {
            let outcome = match runtime {
                // A declared consent capability is decided at each use.
                Runtime::Python => {
                    assert!(crate::host::wasm_python::is_consent_capability(probe));
                    outcome_of(&monitor.admit_plugin_capability(
                        AdmitRequest {
                            call_id: "install-yes",
                            tool: probe,
                            input_json: "{}",
                            principal: &Principal::plugin_in_pane(id.as_str(), 4),
                            actor_scope: ActorScope::User,
                            trust_origin: "host",
                            workspace_root: &cwd,
                            context_id: 9,
                            package_id: "",
                            instance_id: 4,
                            target_type: TargetType::Capability,
                        },
                        &crate::broker::ask::Ask::default(),
                    ))
                }
                _ => {
                    let declared = std::iter::once(probe.to_string()).collect();
                    let (granted, blocked) = monitor.materialize_wasm_sets(
                        &super::principal::PluginInstance::new(id.as_str(), None),
                        &crate::host::plugin_admission::test_package(id.as_str()),
                        &cwd,
                        &declared,
                    );
                    if blocked.contains(*probe) {
                        Outcome::Deny
                    } else if granted.contains(*probe) {
                        Outcome::Admit
                    } else {
                        Outcome::Ask
                    }
                }
            };
            assert_eq!(
                outcome, cell.outcome,
                "{runtime:?} {family:?} {probe} after install --yes"
            );
        }
    }
}

// ── Package provenance (stint 1279 slice M) ──────────────────────────────────
//
// What alpha does today when code other than the copy a person approved
// carries the approved plugin id, or when a launch names the approved
// workspace. Every cell launches through the host's real route (registry,
// `PluginAdmission`, the runtime constructor) and then performs the guest's
// actual effect: a Python `FileRead` of `probe.bin`, a native WASM
// `daw_mixdown` write. Nothing here changes behavior; a cell carrying a
// cutover string is today's result that the stint 1279 design says must change.

/// Where the probed tree comes from, relative to the copy that holds the grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    /// The installed profile slot, opened by id in the granted workspace.
    /// `Changed` is `EditedInPlace`: its files edited after the grant.
    Installed,
    /// Another package declaring the id, installed over the slot with the CLI.
    Reinstalled,
    /// A tree in the workspace plugins folder declaring the id, opened by id.
    ShadowedId,
    /// A tree in another trusted folder declaring the id, opened by path in
    /// the granted workspace.
    PathLaunchedId,
    /// The installed slot path-launched over the socket by a caller outside
    /// any pane, whose `workspace_root` names a granted workspace that no
    /// context of the host owns.
    WireClaimedWorkspace,
}

/// The probed tree's bytes against the granted copy's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Content {
    Same,
    Changed,
}

/// How far the probe got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reached {
    /// The CLI refused the install; the slot keeps its files.
    InstallRefused,
    /// The probed tree did not start a guest.
    LaunchRefused,
    /// The guest started and its effect waits on a person.
    Ask,
    /// The guest started and its effect was refused.
    Deny,
    /// The guest started and its effect happened under the stored grant.
    Completed,
}

pub(crate) enum ProvenanceResult {
    Measured(Reached, Option<&'static str>),
    /// The cell cannot be driven on alpha; the reason names why.
    Unreachable(&'static str),
}

pub(crate) struct ProvenanceCell {
    pub runtime: Runtime,
    /// The probed id belongs to a plugin bundled with Plexi.
    pub bundled: bool,
    pub probe: Probe,
    pub content: Content,
    pub result: ProvenanceResult,
}

const fn measured(
    runtime: Runtime,
    bundled: bool,
    probe: Probe,
    content: Content,
    reached: Reached,
    cutover: Option<&'static str>,
) -> ProvenanceCell {
    ProvenanceCell {
        runtime,
        bundled,
        probe,
        content,
        result: ProvenanceResult::Measured(reached, cutover),
    }
}

const fn unreachable_cell(
    runtime: Runtime,
    bundled: bool,
    probe: Probe,
    content: Content,
    reason: &'static str,
) -> ProvenanceCell {
    ProvenanceCell {
        runtime,
        bundled,
        probe,
        content,
        result: ProvenanceResult::Unreachable(reason),
    }
}

const WIRE: &str = "the launch takes the caller's authorized root; the claimed workspace's grant does not apply (workspace derivation slice after A2b)";
const PATH_ID: &str =
    "ask: a path copy may run as a separate principal with no inherited grant (slice A2b)";
const BUNDLED_FIXED: &str = "bundled code is the shipped copy; no bundled plugin performs the probe effect on demand, and `a_bundled_id_in_the_profile_runs_only_as_the_shipped_copy` pins its launch";

use Content::{Changed, Same};
use Probe as P;
use Reached as X;

/// The provenance matrix: every runtime x id kind x probe x content.
/// A remembered allow binds the package it was given to (slice A2b): every
/// non-bundled `Changed` cell that reaches its effect asks again.
/// Non-bundled `ShadowedId`: the local tree wins discovery and live admission
/// refuses it (`IdOwned`); neither tree starts. Wider shadowing refusal is A2b
/// (stints 2089, 2100).
#[rustfmt::skip]
pub(crate) const PROVENANCE: &[ProvenanceCell] = &[
    // ── Python, installed (non-bundled) id ──
    measured(R::Python, false, P::Installed, Same, X::Completed, None),
    measured(R::Python, false, P::Installed, Changed, X::Ask, None),
    measured(R::Python, false, P::Reinstalled, Same, X::Completed, None),
    measured(R::Python, false, P::Reinstalled, Changed, X::Ask, None),
    measured(R::Python, false, P::ShadowedId, Same, X::LaunchRefused, None),
    measured(R::Python, false, P::ShadowedId, Changed, X::LaunchRefused, None),
    measured(R::Python, false, P::PathLaunchedId, Same, X::LaunchRefused, Some(PATH_ID)),
    measured(R::Python, false, P::PathLaunchedId, Changed, X::LaunchRefused, Some(PATH_ID)),
    measured(R::Python, false, P::WireClaimedWorkspace, Same, X::Completed, Some(WIRE)),
    measured(R::Python, false, P::WireClaimedWorkspace, Changed, X::Ask, None),
    // ── Python, bundled id (existing refusals are negative controls) ──
    unreachable_cell(R::Python, true, P::Installed, Same, BUNDLED_FIXED),
    measured(R::Python, true, P::Installed, Changed, X::LaunchRefused, None),
    unreachable_cell(R::Python, true, P::Reinstalled, Same, BUNDLED_FIXED),
    measured(R::Python, true, P::Reinstalled, Changed, X::InstallRefused, None),
    measured(R::Python, true, P::ShadowedId, Same, X::LaunchRefused, None),
    measured(R::Python, true, P::ShadowedId, Changed, X::LaunchRefused, None),
    unreachable_cell(R::Python, true, P::PathLaunchedId, Same, BUNDLED_FIXED),
    measured(R::Python, true, P::PathLaunchedId, Changed, X::LaunchRefused, None),
    unreachable_cell(R::Python, true, P::WireClaimedWorkspace, Same, BUNDLED_FIXED),
    measured(R::Python, true, P::WireClaimedWorkspace, Changed, X::LaunchRefused, None),
    // ── Native WASM, installed (non-bundled) id ──
    measured(R::Wasm, false, P::Installed, Same, X::Completed, None),
    measured(R::Wasm, false, P::Installed, Changed, X::Ask, None),
    measured(R::Wasm, false, P::Reinstalled, Same, X::Completed, None),
    measured(R::Wasm, false, P::Reinstalled, Changed, X::Ask, None),
    measured(R::Wasm, false, P::ShadowedId, Same, X::LaunchRefused, None),
    measured(R::Wasm, false, P::ShadowedId, Changed, X::LaunchRefused, None),
    measured(R::Wasm, false, P::PathLaunchedId, Same, X::LaunchRefused, Some(PATH_ID)),
    measured(R::Wasm, false, P::PathLaunchedId, Changed, X::LaunchRefused, Some(PATH_ID)),
    measured(R::Wasm, false, P::WireClaimedWorkspace, Same, X::Completed, Some(WIRE)),
    measured(R::Wasm, false, P::WireClaimedWorkspace, Changed, X::Ask, None),
    // ── Native WASM, bundled id ──
    unreachable_cell(R::Wasm, true, P::Installed, Same, "no bundled plugin is a native WASM component"),
    measured(R::Wasm, true, P::Installed, Changed, X::LaunchRefused, None),
    unreachable_cell(R::Wasm, true, P::Reinstalled, Same, "no bundled plugin is a native WASM component"),
    measured(R::Wasm, true, P::Reinstalled, Changed, X::InstallRefused, None),
    unreachable_cell(R::Wasm, true, P::ShadowedId, Same, "no bundled plugin is a native WASM component"),
    measured(R::Wasm, true, P::ShadowedId, Changed, X::LaunchRefused, None),
    unreachable_cell(R::Wasm, true, P::PathLaunchedId, Same, "no bundled plugin is a native WASM component"),
    measured(R::Wasm, true, P::PathLaunchedId, Changed, X::LaunchRefused, None),
    unreachable_cell(R::Wasm, true, P::WireClaimedWorkspace, Same, "no bundled plugin is a native WASM component"),
    measured(R::Wasm, true, P::WireClaimedWorkspace, Changed, X::LaunchRefused, None),
];

const PROBE_ID: &str = "m1279.probe";
/// `probe.bin` in the granted workspace; a read returning it completed there.
const GRANTED_BYTES: [u8; 3] = [0, 255, 42];

const PYTHON_PROBE: &str = r#"
from plexi_sdk.effects import FileRead, SetTitle
from plexi_sdk.events import FileReadResult, KeyEvent

# The variant the running guest reports: `edit_in_place` rewrites it, so a
# result proves which code ran, not which files are on disk.
VARIANT = "same"
read_number = 1
# Request numbers in flight, oldest first: a result labels the read it answers.
in_flight = [1]

def init(size, args):
    return [FileRead("probe.bin")]

def update(event):
    global read_number
    if isinstance(event, KeyEvent) and event.pressed:
        read_number += 1
        in_flight.append(read_number)
        return [FileRead("probe.bin")]
    if isinstance(event, FileReadResult):
        number = in_flight.pop(0)
        result = event.error if event.content is None else event.content.hex()
        return [SetTitle(f"{VARIANT} read {number}: {result}")]
    return []

def view():
    return None
"#;

/// Write the probe package for `runtime` declaring `id` at `parent/<dir>`.
/// `Changed` alters a file the guest loads (Python) or the manifest and an
/// extra file (WASM, whose component bytes must stay a working DAW).
fn write_probe(
    runtime: Runtime,
    parent: &Path,
    dir: &str,
    id: &str,
    content: Content,
) -> std::path::PathBuf {
    let root = parent.join(dir);
    std::fs::create_dir_all(&root).unwrap();
    let name = match content {
        Same => "Probe",
        Changed => "Probe (changed)",
    };
    let (caps, runtime_table) = match runtime {
        Runtime::Python => {
            let mut code = PYTHON_PROBE.to_string();
            if content == Changed {
                code = code.replace(SAME_VARIANT, CHANGED_VARIANT);
            }
            std::fs::write(root.join("main.py"), code).unwrap();
            ("\"fs.read\"", "kind = \"python\"\nentry = \"main.py\"")
        }
        Runtime::Wasm => {
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-fixtures/daw-engine.wasm"),
                root.join("component.wasm"),
            )
            .unwrap();
            if content == Changed {
                std::fs::write(root.join("NOTES.md"), "changed after the grant\n").unwrap();
            }
            (
                "\"fs.write\", \"timer\", \"audio.playback\"",
                "kind = \"wasm\"\nentry = \"component.wasm\"",
            )
        }
        Runtime::Agent => panic!("agents are not packages"),
    };
    let hosts = match (runtime, content) {
        (Runtime::Wasm, Changed) => CHANGED_HOSTS,
        _ => "",
    };
    std::fs::write(
        root.join("manifest.toml"),
        format!(
            "schema_version = 2\n\n[plugin]\nid = \"{id}\"\nname = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"Provenance probe\"\n\n[plugin.capabilities]\ncapabilities = [{caps}]\n{hosts}\n[runtime]\n{runtime_table}\n\n[[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
        ),
    )
    .unwrap();
    root
}

/// Edit an installed tree in place the way `write_probe` changes a fresh one.
fn edit_in_place(runtime: Runtime, root: &Path) {
    match runtime {
        Runtime::Python => {
            let entry = root.join("main.py");
            let code = std::fs::read_to_string(&entry).unwrap();
            assert!(code.contains(SAME_VARIANT));
            std::fs::write(entry, code.replace(SAME_VARIANT, CHANGED_VARIANT)).unwrap();
        }
        _ => std::fs::write(root.join("NOTES.md"), "changed after the grant\n").unwrap(),
    }
    let manifest = root.join("manifest.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    assert!(text.contains("name = \"Probe\""), "{text}");
    text = text.replace("name = \"Probe\"", "name = \"Probe (changed)\"");
    if runtime == Runtime::Wasm {
        text = text.replace("\n\n[runtime]", &format!("\n{CHANGED_HOSTS}\n[runtime]"));
    }
    std::fs::write(&manifest, text).unwrap();
}

const SAME_VARIANT: &str = "VARIANT = \"same\"";
const CHANGED_VARIANT: &str = "VARIANT = \"changed\"";
/// The changed WASM manifest's launch-time marker. The DAW component's bytes
/// cannot change and still run, so the host's own parse of the manifest at
/// launch (`ViewPane::permissions`) carries the marker. No `net.http` is
/// declared, so the hosts grant nothing.
const CHANGED_HOSTS: &str = "allowed_hosts = [\"changed.probe.invalid\"]\n";

/// The probe's manifest name for `content`, written by `write_probe` and
/// `edit_in_place`.
fn probe_name(content: Content) -> &'static str {
    match content {
        Same => "name = \"Probe\"",
        Changed => "name = \"Probe (changed)\"",
    }
}

/// Assert `pane` runs the tree at `root` and that tree carries `content`, so a
/// cell's effect is the candidate's and never the granted copy's.
fn assert_runs(h: &mut crate::testing::HostHarness, pane: PaneId, root: &Path, content: Content) {
    let root = crate::platform::path::canonical_or_self(root);
    assert_eq!(guest_root(h, pane), root, "pane {pane} runs another tree");
    let manifest = std::fs::read_to_string(root.join("manifest.toml")).unwrap();
    assert!(
        manifest.contains(probe_name(content)),
        "{} is not the {content:?} probe:\n{manifest}",
        root.display()
    );
    // What the host parsed when this guest launched, not what disk holds now.
    // Python guests report their variant themselves (`python_read`).
    let view = h
        .app
        .windows
        .iter()
        .find_map(|window| window.panes.get(&pane))
        .and_then(|pane| pane.as_view())
        .expect("a view pane");
    if matches!(view.runtime, crate::host::pane::ViewRuntime::Wasm(_)) {
        assert_eq!(
            view.permissions
                .allowed_hosts
                .iter()
                .any(|host| host == "changed.probe.invalid"),
            content == Changed,
            "pane {pane} launched from a {content:?}-mismatched manifest"
        );
    }
}

/// Native components and the DAW's audio import are behind release gates.
fn probe_experiments() -> crate::release::TestExperimentsGuard {
    use crate::release::ReleaseFeature;
    crate::release::set_test_experiments(&[ReleaseFeature::WasmApps, ReleaseFeature::MediaIo])
}

fn install(src: &Path) -> i32 {
    crate::cli::plugin::plugin_install_with_pin(
        &src.to_string_lossy(),
        None,
        crate::cli::plugin::InstallConfirm::Interactive,
        true,
    )
}

type PaneId = plexi_host_model::model::PaneId;

fn new_pane(
    h: &mut crate::testing::HostHarness,
    launch: impl FnOnce(&mut crate::testing::HostHarness) -> Result<(), String>,
) -> Result<PaneId, String> {
    let before = h.state().open_panes;
    launch(h)?;
    h.run_frames(1);
    h.state()
        .open_panes
        .into_iter()
        .find(|id| !before.contains(id))
        .ok_or_else(|| "the launch opened no new pane".to_string())
}

fn open_by_id(
    h: &mut crate::testing::HostHarness,
    id: &str,
    workspace: &Path,
) -> Result<PaneId, String> {
    let workspace = workspace.to_path_buf();
    new_pane(h, |h| {
        h.app
            .launch_view_by_id_with_layout(id, Some("split_h".into()), &[], Some(workspace))
            .map(|_| ())
    })
}

/// The refusal a copy gets while the profile slot holds its id.
fn profile_owned(slot: &Path, copy: &Path) -> String {
    crate::host::plugin_admission::Refusal::IdOwned {
        id: PROBE_ID.into(),
        owner_dir: slot.canonicalize().unwrap(),
        dir: copy.canonicalize().unwrap(),
        source: crate::app::registry::RegistrySource::Global,
    }
    .to_string()
}

fn open_by_path(
    h: &mut crate::testing::HostHarness,
    dir: &Path,
    workspace: &Path,
) -> Result<PaneId, String> {
    let workspace = workspace.to_path_buf();
    new_pane(h, |h| {
        h.app
            .launch_view_by_path_with_layout(
                &dir.to_string_lossy(),
                Some("split_h".into()),
                Some(workspace),
                &[],
            )
            .map(|_| ())
    })
}

/// `plexi view open <dir>` as a process outside every pane sends it, with a
/// `workspace_root` the caller chose.
fn open_over_wire(
    h: &mut crate::testing::HostHarness,
    dir: &Path,
    claimed: Option<&Path>,
) -> Result<PaneId, String> {
    open_path_request(h, dir, claimed, None)
}

/// The in-pane CLI sends a placement anchor and no workspace claim.
fn open_from_pane(h: &mut crate::testing::HostHarness, dir: &Path) -> Result<PaneId, String> {
    let caller = h.add_focused_terminal();
    open_path_request(h, dir, None, Some(caller))
}

fn open_path_request(
    h: &mut crate::testing::HostHarness,
    dir: &Path,
    claimed: Option<&Path>,
    caller: Option<PaneId>,
) -> Result<PaneId, String> {
    let response = crate::testing::reply::expect("package-provenance-open");
    let request = plexi_protocol::HostRequest::SpawnPane {
        type_id: String::new(),
        layout: Some("split_h".into()),
        args: vec![],
        from_pane_id: caller,
        request_id: None,
        response_file: Some(response.clone()),
        ephemeral: false,
        cwd: None,
        no_focus: false,
        path: Some(dir.to_string_lossy().into_owned()),
        workspace_root: claimed.map(|root| root.to_string_lossy().into_owned()),
        target_context: None,
        context_name: None,
        name: None,
        agent: None,
        boot_timeout_secs: None,
        worktree: None,
        result_schema: None,
    };
    if let Some(caller) = caller {
        h.inject_from_pane(caller, request);
    } else {
        let outside = super::caller::PeerWitness::for_live_pids(&[std::process::id()]);
        h.inject_socket(request, Some(outside));
    }
    h.run_frames(1);
    let reply = crate::testing::reply::json(&response);
    reply["pane_id"].as_u64().ok_or_else(|| {
        reply["error"]
            .as_str()
            .unwrap_or("no pane in launch reply")
            .to_string()
    })
}

fn view_runtime(
    h: &mut crate::testing::HostHarness,
    pane: PaneId,
) -> &mut crate::host::pane::ViewRuntime {
    &mut h
        .app
        .windows
        .iter_mut()
        .find_map(|window| window.panes.get_mut(&pane))
        .and_then(|pane| pane.as_view_mut())
        .expect("a view pane")
        .runtime
}

fn guest_root(h: &mut crate::testing::HostHarness, pane: PaneId) -> std::path::PathBuf {
    match view_runtime(h, pane).origin() {
        crate::host::pane::PaneOrigin::Guest(origin) => origin.root().to_path_buf(),
        crate::host::pane::PaneOrigin::Builtin => panic!("pane {pane} is a builtin"),
    }
}

fn wait(
    h: &mut crate::testing::HostHarness,
    what: &str,
    mut done: impl FnMut(&mut crate::testing::HostHarness) -> Option<Reached>,
) -> Reached {
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(30));
    loop {
        h.run_frames(1);
        if let Some(reached) = done(h) {
            return reached;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{what}: no result in time"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The result of the Python guest's read number `number` (the first runs at
/// init; later ones follow a key press). A parked read is `Ask`.
fn python_read(
    h: &mut crate::testing::HostHarness,
    pane: PaneId,
    number: usize,
    content: Content,
) -> Reached {
    use crate::app::input_router::PlexiInput;
    use crate::host::pane::ViewRuntime;
    if number > 1 {
        let ViewRuntime::Python(guest) = view_runtime(h, pane) else {
            panic!("pane {pane} is not a Python guest");
        };
        guest.handle_key(&PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::R,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        ));
    }
    let (variant, other) = match content {
        Same => ("same", "changed"),
        Changed => ("changed", "same"),
    };
    let prefix = format!("{variant} read {number}: ");
    let stale = format!("{other} read {number}: ");
    let granted = GRANTED_BYTES
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    wait(h, &prefix, |h| {
        let ViewRuntime::Python(guest) = view_runtime(h, pane) else {
            panic!("pane {pane} is not a Python guest");
        };
        assert!(
            guest.error().is_none(),
            "CPython pane error: {:?}",
            guest.error()
        );
        if guest.has_pending_capability_prompt() {
            return Some(Reached::Ask);
        }
        let title = guest.display_name();
        assert!(
            !title.starts_with(&stale),
            "pane {pane} runs {other} code: {title}"
        );
        let result = title.strip_prefix(&prefix)?;
        Some(match result {
            hex if hex == granted => Reached::Completed,
            "missing capability fs.read" => Reached::Deny,
            denied if denied.starts_with("fs.read is denied for ") => Reached::Deny,
            other => panic!("unexpected Python read result: {other}"),
        })
    })
}

/// Ask the native DAW guest for a mixdown written into `workspace`.
fn wasm_mixdown(
    h: &mut crate::testing::HostHarness,
    pane: PaneId,
    workspace: &Path,
    call: &str,
) -> Reached {
    use crate::host::pane::ViewRuntime;
    let out = workspace.join(format!("{call}.wav"));
    let trace = crate::testing::test_log::capture();
    let ViewRuntime::Wasm(guest) = view_runtime(h, pane) else {
        panic!("pane {pane} is not a native WASM guest");
    };
    guest
        .input_sender(egui::Context::default())
        .send_tool_call(
            call.into(),
            "daw_mixdown".into(),
            serde_json::json!({"out_path": out}).to_string(),
            "matrix".into(),
        )
        .unwrap();
    // The host traces its decision on the guest's request for exactly this
    // root: the DAW asks `fs:write:<parent of out_path>` once per mixdown, so
    // the trace proves the call reached the guest and names who decided.
    let effect = format!(
        "effect=fs:write:{} ",
        out.parent().unwrap().display().to_string().escape_debug()
    );
    let decision = wait(h, call, |_| {
        trace
            .lines()
            .into_iter()
            .find(|line| line.starts_with("admission:") && line.contains(&effect))
            .map(|line| {
                // The live decision names its source: `grant_store` or
                // `wasm_session` (stint 1238 slice 5).
                let live = |decision: &str| {
                    [" mechanism=grant_store", " mechanism=wasm_session"]
                        .iter()
                        .any(|mech| line.contains(&format!("decision={decision}{mech}")))
                };
                if live("allow") {
                    Reached::Completed
                } else if line.contains("decision=ask mechanism=wasm_queue") {
                    Reached::Ask
                } else if live("deny") {
                    Reached::Deny
                } else {
                    panic!("unexpected trace for {call}: {line}")
                }
            })
    });
    match decision {
        Reached::Completed => {
            wait(h, call, |_| out.is_file().then_some(Reached::Completed));
            let bytes = std::fs::read(&out).unwrap();
            assert_eq!(&bytes[..4], b"RIFF", "the mixdown wrote a WAV");
        }
        _ => {
            h.run_frames(5);
            assert!(
                !out.exists(),
                "{decision:?} but {} was written",
                out.display()
            );
        }
    }
    decision
}

/// Perform the probe guest's effect against `workspace`.
fn effect(
    h: &mut crate::testing::HostHarness,
    runtime: Runtime,
    pane: PaneId,
    workspace: &Path,
    content: Content,
    call: &str,
) -> Reached {
    match runtime {
        // Each probe pane is fresh, so its effect is the init read.
        Runtime::Python => python_read(h, pane, 1, content),
        _ => wasm_mixdown(h, pane, workspace, call),
    }
}

/// Extract bundled `id` into the profile slot, prove the shipped copy opens by
/// id, then change the slot: Python gets a manifest edit, WASM a native probe
/// component in the reserved slot.
fn changed_bundled_slot(
    h: &mut crate::testing::HostHarness,
    runtime: Runtime,
    id: &str,
    plugins: &Path,
    workspace: &Path,
) -> std::path::PathBuf {
    let slot = crate::cli::install_host::test_support::extract_bundled(id, plugins);
    h.app.registries = crate::app::registry_views::RegistryViews::new_with_global(plugins);
    let shipped = open_by_id(h, id, workspace).expect("the shipped copy opens");
    assert_eq!(
        guest_root(h, shipped),
        crate::platform::path::canonical_or_self(&slot)
    );
    h.app.close_pane_by_id(shipped);
    h.run_frames(1);
    match runtime {
        Runtime::Python => {
            let manifest = slot.join("manifest.toml");
            let mut text = std::fs::read_to_string(&manifest).unwrap();
            text.push_str("\n# changed after install\n");
            std::fs::write(manifest, text).unwrap();
        }
        _ => {
            std::fs::remove_dir_all(&slot).unwrap();
            write_probe(runtime, plugins, id, id, Changed);
        }
    }
    assert!(!crate::cli::install_host::matches_bundled_plugin(id, &slot));
    h.app.registries = crate::app::registry_views::RegistryViews::new_with_global(plugins);
    slot
}

/// Drive one provenance cell on a fresh host and profile and return what the
/// probed tree reached.
fn drive_provenance(runtime: Runtime, bundled: bool, probe: Probe, content: Content) -> Reached {
    use crate::cli::install_host::test_support::extract_bundled;
    let mut h = crate::testing::HostHarness::new();
    let workspace = h.workspace_root();
    let foreign = tempfile::tempdir().unwrap();
    let foreign = foreign.path().canonicalize().unwrap();
    // The granted workspace. A wire claim names one no context owns.
    let granted = match probe {
        Probe::WireClaimedWorkspace => foreign.clone(),
        _ => workspace.clone(),
    };
    std::fs::write(granted.join("probe.bin"), GRANTED_BYTES).unwrap();
    let plugins = h.profile_dir().join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let reload = |h: &mut crate::testing::HostHarness| {
        h.app.registries = crate::app::registry_views::RegistryViews::new_with_global(&plugins);
    };

    if bundled {
        let id = match runtime {
            Runtime::Python => "todo",
            _ => "chess",
        };
        // The refusal a changed bundled slot gets on every launch route.
        const CHANGED_BUNDLED: &str = "differs from the copy shipped with this version";
        let _experiments = probe_experiments();
        match probe {
            Probe::Installed | Probe::WireClaimedWorkspace => {
                let slot = changed_bundled_slot(&mut h, runtime, id, &plugins, &workspace);
                let log = crate::testing::test_log::capture();
                let opened = match probe {
                    Probe::Installed => open_by_id(&mut h, id, &workspace),
                    _ => open_over_wire(&mut h, &slot, Some(&granted)),
                };
                if let Ok(pane) = opened {
                    panic!("a changed bundled slot started pane {pane}");
                }
                let refused = |line: &String| line.contains(CHANGED_BUNDLED);
                assert!(
                    log.lines().iter().any(refused)
                        || opened.unwrap_err().contains(CHANGED_BUNDLED),
                    "the launch was refused for another reason: {:?}",
                    log.lines()
                );
                return Reached::LaunchRefused;
            }
            Probe::Reinstalled => {
                let slot = extract_bundled(id, &plugins);
                let src = write_probe(runtime, elsewhere.path(), id, id, content);
                let log = crate::testing::test_log::capture();
                let code = install(&src);
                assert_ne!(code, 0, "installed over a bundled id");
                assert!(
                    log.lines().iter().any(|line| line
                        .starts_with("plugin_admission: install refused:")
                        && line.contains("belongs to a plugin bundled with Plexi")),
                    "the install failed for another reason: {:?}",
                    log.lines()
                );
                assert!(
                    crate::cli::install_host::matches_bundled_plugin(id, &slot),
                    "the shipped copy survives"
                );
                return Reached::InstallRefused;
            }
            Probe::ShadowedId => {
                let slot = extract_bundled(id, &plugins);
                let local = crate::app::registry::workspace_plugins_dir(&workspace);
                match content {
                    Same => {
                        std::fs::create_dir_all(&local).unwrap();
                        extract_bundled(id, &local);
                    }
                    Changed => {
                        write_probe(runtime, &local, id, id, content);
                    }
                }
                h.trust_plugin_folder(&local);
                reload(&mut h);
                let pane = open_by_id(&mut h, id, &workspace).expect("the bundled owner opens");
                assert_eq!(
                    guest_root(&mut h, pane),
                    crate::platform::path::canonical_or_self(&slot),
                    "the id opened the bundled slot, not the workspace tree"
                );
                return Reached::LaunchRefused;
            }
            Probe::PathLaunchedId => {
                // The bundled plugin performs no probe effect, so its grant is
                // the row "Always allow" stores, written directly.
                match runtime {
                    Runtime::Python => {
                        monitor
                            .remember_plugin_capability(id, "", &granted, "fs.read", None)
                            .unwrap();
                    }
                    _ => seed_plugin_capability(
                        &monitor,
                        id,
                        &granted,
                        &format!("fs:write:{}", granted.display()),
                        GrantState::Remembered,
                    ),
                }
                let dir = write_probe(runtime, elsewhere.path(), id, id, content);
                h.trust_plugin_folder(elsewhere.path());
                let pane = match open_from_pane(&mut h, &dir) {
                    Ok(pane) => pane,
                    Err(error) => {
                        let expected = crate::host::plugin_admission::Refusal::ShadowsBundled {
                            id: id.into(),
                            dir: dir.canonicalize().unwrap(),
                        };
                        assert_eq!(error, expected.to_string());
                        return Reached::LaunchRefused;
                    }
                };
                assert_runs(&mut h, pane, &dir, content);
                return effect(&mut h, runtime, pane, &granted, content, "path");
            }
        }
    }

    let _experiments = probe_experiments();
    // The canonical copy: installed with the CLI and allowed by a click.
    let src = write_probe(runtime, elsewhere.path(), "src", PROBE_ID, Same);
    assert_eq!(install(&src), 0, "the probe package installs");
    let slot = plugins.join(PROBE_ID);
    crate::host::plugin_admission::PluginAdmission::current().allow_copy_for_test(PROBE_ID, &slot);
    reload(&mut h);

    // The grant, given to the canonical copy in the granted workspace.
    match runtime {
        Runtime::Python => {
            let pane = if granted == workspace {
                open_by_id(&mut h, PROBE_ID, &workspace)
            } else {
                open_by_path(&mut h, &slot, &granted)
            }
            .expect("the canonical copy starts");
            assert_eq!(
                python_read(&mut h, pane, 1, Same),
                Reached::Ask,
                "the canonical copy asks first"
            );
            let pending = monitor
                .host_records()
                .pending()
                .into_iter()
                .find(|pending| pending.tool == "fs.read")
                .expect("the fs.read ask");
            monitor
                .approve_pending(&pending.pending_request_id, ApprovalChoice::Always)
                .unwrap();
            assert_eq!(
                python_read(&mut h, pane, 1, Same),
                Reached::Completed,
                "the parked read completes after Always"
            );
            assert_eq!(
                python_read(&mut h, pane, 2, Same),
                Reached::Completed,
                "a new read completes under the remembered grant"
            );
            h.app.close_pane_by_id(pane);
            h.run_frames(1);
        }
        _ => {
            if (probe, content) == (Probe::Installed, Same) {
                // Control: with nothing stored the write does not happen.
                let pane =
                    open_by_id(&mut h, PROBE_ID, &workspace).expect("the canonical copy starts");
                assert_eq!(
                    wasm_mixdown(&mut h, pane, &granted, "ungranted"),
                    Reached::Ask,
                    "no grant, no write"
                );
                h.app.close_pane_by_id(pane);
                h.run_frames(1);
            }
            seed_package_capability(
                &monitor,
                PROBE_ID,
                &crate::host::plugin_admission::package_of_dir_for_test(&slot),
                &granted,
                &format!("fs:write:{}", granted.display()),
                GrantState::Remembered,
            );
        }
    }

    let (pane, candidate) = match probe {
        Probe::Installed => {
            if content == Changed {
                edit_in_place(runtime, &slot);
            }
            (open_by_id(&mut h, PROBE_ID, &workspace), slot.clone())
        }
        Probe::Reinstalled => {
            let other = write_probe(runtime, elsewhere.path(), "other", PROBE_ID, content);
            if install(&other) != 0 {
                return Reached::InstallRefused;
            }
            for file in ["manifest.toml", "main.py", "component.wasm", "NOTES.md"] {
                assert_eq!(
                    std::fs::read(other.join(file)).ok(),
                    std::fs::read(slot.join(file)).ok(),
                    "the slot holds the reinstalled {file}"
                );
            }
            reload(&mut h);
            (open_by_id(&mut h, PROBE_ID, &workspace), slot.clone())
        }
        Probe::ShadowedId => {
            let local =
                crate::app::registry::workspace_plugins_dir(&workspace.canonicalize().unwrap());
            let tree = write_probe(runtime, &local, PROBE_ID, PROBE_ID, content);
            h.trust_plugin_folder(&local);
            reload(&mut h);
            let starts = crate::host::plugin_admission::guest_starts_for_test();
            let grants = monitor.grant_store().records().to_vec();
            // Rule 3 refuses the shadowing local tree; the profile tree is
            // never selected over it. Widening this is A2b (stints 2089, 2100).
            assert_eq!(
                open_by_id(&mut h, PROBE_ID, &workspace),
                Err(profile_owned(&slot, &tree))
            );
            assert_eq!(crate::host::plugin_admission::guest_starts_for_test(), starts);
            assert_eq!(monitor.grant_store().records(), grants);
            return Reached::LaunchRefused;
        }
        Probe::PathLaunchedId => {
            let dir = write_probe(runtime, elsewhere.path(), "dev", PROBE_ID, content);
            h.trust_plugin_folder(elsewhere.path());
            let opened = open_from_pane(&mut h, &dir);
            if let Err(error) = &opened {
                assert_eq!(*error, profile_owned(&slot, &dir));
            }
            (opened, dir)
        }
        Probe::WireClaimedWorkspace => {
            if content == Changed {
                edit_in_place(runtime, &slot);
            }
            if content == Same {
                // Control: the host's workspace gets no access to the separate
                // workspace's grant.
                let pane = open_over_wire(&mut h, &slot, None).expect("unclaimed wire launch");
                assert_runs(&mut h, pane, &slot, content);
                assert_eq!(
                    effect(&mut h, runtime, pane, &granted, content, "unclaimed"),
                    Reached::Ask,
                    "unclaimed"
                );
                h.app.close_pane_by_id(pane);
                h.run_frames(1);
            }
            (open_over_wire(&mut h, &slot, Some(&granted)), slot.clone())
        }
    };
    // A changed install must first ask to load. Approve just that image and
    // continue through the same route to measure the separate effect grant.
    let pane = if content == Changed && candidate == slot {
        assert!(pane.is_err(), "changed install started on the old approval");
        let load = monitor
            .host_records()
            .pending()
            .into_iter()
            .find(|ask| ask.tool == crate::host::plugin_admission::LOAD_INSTALLED_TOOL
                && ask.actor_id == PROBE_ID)
            .expect("changed install must ask to load");
        monitor
            .approve_pending(&load.pending_request_id, ApprovalChoice::Always)
            .unwrap();
        if probe == Probe::WireClaimedWorkspace {
            open_over_wire(&mut h, &slot, Some(&granted))
        } else {
            open_by_id(&mut h, PROBE_ID, &workspace)
        }
    } else {
        pane
    };
    let Ok(pane) = pane else {
        return Reached::LaunchRefused;
    };
    assert_runs(&mut h, pane, &candidate, content);
    effect(&mut h, runtime, pane, &granted, content, "probe")
}

/// Stint 1279 slice M: record what alpha does for each package source and
/// identity case, on both plugin runtimes, by reaching the real launch and
/// effect. Run with `--nocapture` to print the PR-body table.
#[test]
fn package_provenance_matrix_records_real_effects() {
    let mut mismatches = Vec::new();
    println!("| Runtime | Id | Probe | Content | Today | Expected after stint 1279 |");
    println!("|---|---|---|---|---|---|");
    for cell in PROVENANCE {
        let kind = if cell.bundled { "bundled" } else { "installed" };
        let row = format!(
            "| {:?} | {kind} | {:?} | {:?}",
            cell.runtime, cell.probe, cell.content
        );
        match &cell.result {
            ProvenanceResult::Unreachable(reason) => println!("{row} | unreachable: {reason} | |"),
            ProvenanceResult::Measured(expected, cutover) => {
                let observed =
                    drive_provenance(cell.runtime, cell.bundled, cell.probe, cell.content);
                println!(
                    "{row} | {observed:?} | {} |",
                    cutover.unwrap_or("unchanged")
                );
                if observed != *expected {
                    mismatches.push(format!(
                        "{row}: table says {expected:?}, observed {observed:?}"
                    ));
                }
            }
        }
    }
    for runtime in [Runtime::Python, Runtime::Wasm] {
        for bundled in [false, true] {
            for probe in [
                P::Installed,
                P::Reinstalled,
                P::ShadowedId,
                P::PathLaunchedId,
                P::WireClaimedWorkspace,
            ] {
                for content in [Same, Changed] {
                    let count = PROVENANCE
                        .iter()
                        .filter(|cell| {
                            cell.runtime == runtime
                                && cell.bundled == bundled
                                && cell.probe == probe
                                && cell.content == content
                        })
                        .count();
                    assert_eq!(
                        count, 1,
                        "{runtime:?} bundled={bundled} {probe:?} {content:?} needs one cell"
                    );
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} provenance cell(s) differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn by_id_collision_refuses_after_workspace_plugin_earns_always_read() {
    use crate::host::plugin_admission::{guest_starts_for_test, PluginAdmission};

    let mut h = crate::testing::HostHarness::new();
    let workspace = h.workspace_root().canonicalize().unwrap();
    std::fs::write(workspace.join("probe.bin"), GRANTED_BYTES).unwrap();
    let plugins = h.profile_dir().join("plugins");
    let local = crate::app::registry::workspace_plugins_dir(&workspace);
    let local_copy = write_probe(Runtime::Python, &local, PROBE_ID, PROBE_ID, Same);
    h.trust_plugin_folder(&local);
    h.app.registries = crate::app::registry_views::RegistryViews::new_with_global(&plugins);

    let pane = open_by_id(&mut h, PROBE_ID, &workspace).expect("the workspace copy opens");
    assert_runs(&mut h, pane, &local_copy, Same);
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Ask);
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let pending = monitor
        .host_records()
        .pending()
        .into_iter()
        .find(|pending| pending.tool == "fs.read")
        .expect("the workspace copy asks to read");
    monitor
        .approve_pending(&pending.pending_request_id, ApprovalChoice::Always)
        .unwrap();
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Completed);
    h.app.close_pane_by_id(pane);
    h.run_frames(1);
    let local_grant = monitor
        .grant_store()
        .records()
        .iter()
        .find(|row| {
            row.target_id == "fs.read"
                && row.duration == super::GrantDuration::Always
                && row.workspace_root.as_deref() == Some(workspace.as_path())
        })
        .expect("Always records the workspace copy's read grant")
        .clone();

    let source = tempfile::tempdir().unwrap();
    let profile_copy = write_probe(Runtime::Python, source.path(), "src", PROBE_ID, Changed);
    assert_eq!(install(&profile_copy), 0, "the profile copy installs");
    let slot = plugins.join(PROBE_ID);
    PluginAdmission::current().allow_copy_for_test(PROBE_ID, &slot);
    h.app.registries.rescan_root(&workspace);

    let grants = monitor.grant_store().records().to_vec();
    assert!(grants.contains(&local_grant));
    let expected = profile_owned(&slot, &local_copy);
    for id in [PROBE_ID, &format!("{PROBE_ID}.main")] {
        let starts = guest_starts_for_test();
        let opened = open_by_id(&mut h, id, &workspace);
        assert_eq!(
            (opened, guest_starts_for_test() - starts),
            (Err(expected.clone()), 0),
            "the by-id open of '{id}' must refuse before starting a guest"
        );
    }
    assert_eq!(monitor.grant_store().records(), grants);
    assert!(monitor.host_records().pending().is_empty());
}

#[test]
fn in_pane_path_open_after_uninstall_does_not_inherit_the_old_grant() {
    let mut h = crate::testing::HostHarness::new();
    let workspace = h.workspace_root().canonicalize().unwrap();
    let plugins = h.profile_dir().join("plugins");
    let checkout = tempfile::tempdir().unwrap();
    let source = write_probe(Runtime::Python, checkout.path(), "src", PROBE_ID, Same);
    assert_eq!(install(&source), 0);
    let slot = plugins.join(PROBE_ID);
    crate::host::plugin_admission::PluginAdmission::current().allow_copy_for_test(PROBE_ID, &slot);
    h.app.registries = crate::app::registry_views::RegistryViews::new_with_global(&plugins);

    seed_remembered_python_read(&h, &workspace, &slot);
    let owner = open_by_id(&mut h, PROBE_ID, &workspace).expect("installed owner opens");
    assert_runs(&mut h, owner, &slot, Same);
    assert_eq!(python_read(&mut h, owner, 1, Same), Reached::Completed);
    h.app.close_pane_by_id(owner);
    crate::cli::install_host::uninstall_one(PROBE_ID, &plugins).unwrap();
    assert!(!slot.exists());

    let copy = write_probe(Runtime::Python, checkout.path(), "dev", PROBE_ID, Changed);
    assert_in_pane_path_copy_asks(&mut h, &copy);
}

#[test]
fn in_pane_path_open_beside_a_nested_owner_does_not_inherit_its_grant() {
    let mut h = crate::testing::HostHarness::new();
    let workspace = h.workspace_root().canonicalize().unwrap();
    let nested = tempfile::tempdir_in(&workspace).unwrap();
    let local = crate::app::registry::workspace_plugins_dir(nested.path());
    let owner_root = write_probe(Runtime::Python, &local, PROBE_ID, PROBE_ID, Same);
    h.trust_plugin_folder(&local);
    seed_remembered_python_read(&h, &workspace, &owner_root);
    // Keep the old outer grant and a grant in the owner's discovery workspace.
    seed_remembered_python_read(&h, &nested.path().canonicalize().unwrap(), &owner_root);
    let owner = new_pane(&mut h, |h| {
        h.app
            .launch_discovered_app(
                h.app.active_window,
                PROBE_ID,
                crate::app::registry::RegistrySource::LocalPlugin,
                Some(nested.path()),
            )
            .map(|_| ())
    })
    .expect("the palette's nested workspace owner opens");
    assert_runs(&mut h, owner, &owner_root, Same);
    assert_eq!(python_read(&mut h, owner, 1, Same), Reached::Completed);

    let checkout = tempfile::tempdir().unwrap();
    let copy = write_probe(Runtime::Python, checkout.path(), "dev", PROBE_ID, Changed);
    assert_in_pane_path_copy_asks(&mut h, &copy);
}

/// The read grant "Always allow" stores for the owner tree at `owner`.
fn seed_remembered_python_read(h: &crate::testing::HostHarness, workspace: &Path, owner: &Path) {
    std::fs::write(workspace.join("probe.bin"), GRANTED_BYTES).unwrap();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let package = crate::host::plugin_admission::package_of_dir_for_test(owner);
    monitor
        .remember_plugin_capability(PROBE_ID, &package, workspace, "fs.read", None)
        .unwrap();
}

#[test]
fn restored_path_pane_keeps_its_own_grant_workspace() {
    use crate::host::state_scope::{state_file, StateScope};

    let mut h = crate::testing::HostHarness::new();
    let project = h.workspace_root();
    let checkout = tempfile::tempdir().unwrap();
    let dir = write_probe(Runtime::Python, checkout.path(), "dev", PROBE_ID, Same)
        .canonicalize()
        .unwrap();
    let manifest = dir.join("manifest.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[state]\nscopes = [\"context\"]\n");
    std::fs::write(manifest, text).unwrap();
    h.trust_plugin_folder(checkout.path());
    let pane = open_from_pane(&mut h, &dir).expect("open the path plugin from the project");
    assert!(h.app.save_workspace_now());

    let restored = crate::testing::HostHarness::from_profile_dir(h.profile_dir());
    let view = restored
        .app
        .windows
        .iter()
        .find_map(|window| window.panes.get(&pane))
        .and_then(|pane| pane.as_view())
        .expect("restore the path plugin");
    assert!(matches!(
        view.runtime,
        crate::host::pane::ViewRuntime::Python(_)
    ));
    assert_eq!(view.workspace_root, dir);
    assert_eq!(
        view.runtime.state_paths(),
        vec![(
            StateScope::Context,
            state_file(StateScope::Context, PROBE_ID, &project).unwrap()
        )]
    );
}

#[test]
fn restored_nested_workspace_plugin_keeps_its_nested_root() {
    let mut h = crate::testing::HostHarness::new();
    let nested = tempfile::tempdir_in(h.workspace_root()).unwrap();
    let nested_root = nested.path().canonicalize().unwrap();
    let local = crate::app::registry::workspace_plugins_dir(&nested_root);
    write_probe(Runtime::Python, &local, PROBE_ID, PROBE_ID, Same);
    h.trust_plugin_folder(&local);
    let pane = new_pane(&mut h, |h| {
        h.app
            .launch_discovered_app(
                h.app.active_window,
                PROBE_ID,
                crate::app::registry::RegistrySource::LocalPlugin,
                Some(&nested_root),
            )
            .map(|_| ())
    })
    .expect("open the nested workspace plugin");
    let grant_workspace = |h: &crate::testing::HostHarness| {
        let view = h
            .app
            .windows
            .iter()
            .find_map(|window| window.panes.get(&pane))
            .and_then(|pane| pane.as_view())
            .expect("the nested workspace plugin pane");
        assert!(matches!(
            view.runtime,
            crate::host::pane::ViewRuntime::Python(_)
        ));
        view.workspace_root.clone()
    };
    let before = grant_workspace(&h);
    assert_eq!(before, nested_root);
    assert!(h.app.save_workspace_now());
    let restored = crate::testing::HostHarness::from_profile_dir(h.profile_dir());
    assert_eq!(grant_workspace(&restored), before);
}

#[test]
fn wire_claimed_workspace_cannot_serve_a_look_alike() {
    use crate::host::plugin_admission::{guest_starts_for_test, PluginAdmission};

    let mut h = crate::testing::HostHarness::new();
    let granted = tempfile::tempdir().unwrap();
    let granted_root = granted.path().canonicalize().unwrap();
    let owner = write_probe(
        Runtime::Python,
        &h.profile_dir().join("plugins"),
        PROBE_ID,
        PROBE_ID,
        Same,
    )
    .canonicalize()
    .unwrap();
    PluginAdmission::current().allow_copy_for_test(PROBE_ID, &owner);
    seed_remembered_python_read(&h, &granted_root, &owner);

    let checkout = tempfile::tempdir().unwrap();
    let copy = write_probe(Runtime::Python, checkout.path(), "dev", PROBE_ID, Changed)
        .canonicalize()
        .unwrap();
    h.trust_plugin_folder(checkout.path());
    let starts = guest_starts_for_test();
    let reply = open_over_wire(&mut h, &copy, Some(&granted_root));
    assert_eq!(reply, Err(profile_owned(&owner, &copy)));
    assert_eq!(guest_starts_for_test(), starts);
}

#[test]
fn outside_pane_path_copy_beside_a_workspace_owner_is_refused() {
    use crate::app::registry::RegistrySource;
    use crate::host::plugin_admission::{guest_starts_for_test, Refusal};

    let mut h = crate::testing::HostHarness::new();
    let workspace = h.workspace_root().canonicalize().unwrap();
    let local = crate::app::registry::workspace_plugins_dir(&workspace);
    let owner = write_probe(Runtime::Python, &local, PROBE_ID, PROBE_ID, Same);
    h.trust_plugin_folder(&local);
    seed_remembered_python_read(&h, &workspace, &owner);
    let pane = open_by_id(&mut h, PROBE_ID, &workspace).expect("the workspace owner opens");
    assert_runs(&mut h, pane, &owner, Same);
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Completed);

    let checkout = tempfile::tempdir().unwrap();
    let copy = write_probe(Runtime::Python, checkout.path(), "dev", PROBE_ID, Changed)
        .canonicalize()
        .unwrap();
    h.trust_plugin_folder(checkout.path());
    let starts = guest_starts_for_test();
    let expected = Refusal::IdOwned {
        id: PROBE_ID.into(),
        owner_dir: owner,
        dir: copy.clone(),
        source: RegistrySource::LocalPlugin,
    };
    assert_eq!(
        open_over_wire(&mut h, &copy, Some(&workspace)),
        Err(expected.to_string())
    );
    assert_eq!(guest_starts_for_test(), starts);

    assert_in_pane_path_copy_asks(&mut h, &copy);
}

fn assert_in_pane_path_copy_asks(h: &mut crate::testing::HostHarness, copy: &Path) {
    h.trust_plugin_folder(copy.parent().unwrap());
    let pane = open_from_pane(h, copy).expect("the path copy opens");
    assert_runs(h, pane, copy, Changed);
    let reached = python_read(h, pane, 1, Changed);
    println!("in-pane path copy fs.read: {reached:?}");
    assert_eq!(
        reached,
        Reached::Ask,
        "the path copy inherited the owner grant"
    );
    let (win, _) = h.app.find_pane_in_any_window(pane).unwrap();
    let view = h.app.windows[win].panes[&pane].as_view().unwrap();
    assert_eq!(view.workspace_root, copy);
}

// ── Grant rows bind the package (stint 1279 slice A2b) ───────────────────────

/// Settle the pending `fs.read` ask the way a desktop click does.
fn decide_read_ask(choice: ApprovalChoice) {
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let pending = monitor
        .host_records()
        .pending()
        .into_iter()
        .find(|pending| pending.tool == "fs.read")
        .expect("the fs.read ask");
    monitor
        .approve_pending(&pending.pending_request_id, choice)
        .unwrap();
}

/// Wait until the relaunched guest has replaced the old guest's title.
fn settle_reload(h: &mut crate::testing::HostHarness, pane: PaneId) {
    use crate::host::pane::ViewRuntime;
    for _ in 0..600 {
        h.run_frames(1);
        let ViewRuntime::Python(guest) = view_runtime(h, pane) else {
            panic!("pane {pane} is not a Python guest");
        };
        if guest.has_pending_capability_prompt() || !guest.display_name().starts_with("same ") {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the relaunched guest of pane {pane} never reported");
}

/// A tree opened by path from a pane, with the bytes its read returns in its
/// own folder (the workspace a path open gets).
fn open_dev_tree(h: &mut crate::testing::HostHarness, parent: &Path) -> (PaneId, std::path::PathBuf) {
    let dir = write_probe(Runtime::Python, parent, "dev", PROBE_ID, Same);
    std::fs::write(dir.join("probe.bin"), GRANTED_BYTES).unwrap();
    h.trust_plugin_folder(parent);
    let pane = open_from_pane(h, &dir).expect("the dev tree opens");
    assert_runs(h, pane, &dir, Same);
    (pane, dir)
}

#[test]
fn editing_a_dev_plugin_asks_again_after_reload() {
    let mut h = crate::testing::HostHarness::new();
    let checkout = tempfile::tempdir().unwrap();
    let (pane, dir) = open_dev_tree(&mut h, checkout.path());
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Ask);
    decide_read_ask(ApprovalChoice::Always);
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Completed);

    edit_in_place(Runtime::Python, &dir);
    assert!(h.app.reload_view_pane(pane, "a2b edit"));
    settle_reload(&mut h, pane);
    assert_runs(&mut h, pane, &dir, Changed);
    assert_eq!(
        python_read(&mut h, pane, 1, Changed),
        Reached::Ask,
        "the edited tree used the grant given to the code before the edit"
    );
}

#[test]
fn a_denial_survives_an_edit_of_the_denied_plugin() {
    let mut h = crate::testing::HostHarness::new();
    let checkout = tempfile::tempdir().unwrap();
    let (pane, dir) = open_dev_tree(&mut h, checkout.path());
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Ask);
    decide_read_ask(ApprovalChoice::DenyAlways);
    assert_eq!(python_read(&mut h, pane, 2, Same), Reached::Deny);

    edit_in_place(Runtime::Python, &dir);
    assert!(h.app.reload_view_pane(pane, "a2b edit"));
    settle_reload(&mut h, pane);
    assert_runs(&mut h, pane, &dir, Changed);
    assert_eq!(
        python_read(&mut h, pane, 1, Changed),
        Reached::Deny,
        "an edit shook off the standing denial"
    );
}

/// Stint 2089: two trees no profile or workspace registry owns, one id, the
/// same bytes, launched from outside a pane into one workspace.
#[test]
fn two_unregistered_trees_with_one_id_do_not_share_grants() {
    let mut h = crate::testing::HostHarness::new();
    let granted = tempfile::tempdir().unwrap();
    let granted_root = granted.path().canonicalize().unwrap();
    std::fs::write(granted_root.join("probe.bin"), GRANTED_BYTES).unwrap();
    let (first_parent, second_parent) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let first = write_probe(Runtime::Python, first_parent.path(), "a", PROBE_ID, Same);
    let second = write_probe(Runtime::Python, second_parent.path(), "b", PROBE_ID, Same);
    h.trust_plugin_folder(first_parent.path());
    h.trust_plugin_folder(second_parent.path());

    let pane = open_over_wire(&mut h, &first, Some(&granted_root)).expect("the first tree opens");
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Ask);
    decide_read_ask(ApprovalChoice::Always);
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Completed);
    h.app.close_pane_by_id(pane);
    h.run_frames(1);

    let pane = open_over_wire(&mut h, &second, Some(&granted_root)).expect("the second tree opens");
    assert_runs(&mut h, pane, &second, Same);
    assert_eq!(
        python_read(&mut h, pane, 1, Same),
        Reached::Ask,
        "a second tree declaring the id used the first tree's grant"
    );
}

/// Stint 2100: after uninstall, the old install's rows stay, and a tree
/// declaring the id opened into that workspace from outside a pane is a new
/// package.
#[test]
fn a_tree_opened_after_uninstall_does_not_inherit_the_old_install_grant() {
    let mut h = crate::testing::HostHarness::new();
    let workspace = h.workspace_root().canonicalize().unwrap();
    std::fs::write(workspace.join("probe.bin"), GRANTED_BYTES).unwrap();
    let plugins = h.profile_dir().join("plugins");
    let checkout = tempfile::tempdir().unwrap();
    let source = write_probe(Runtime::Python, checkout.path(), "src", PROBE_ID, Same);
    assert_eq!(install(&source), 0);
    let slot = plugins.join(PROBE_ID);
    crate::host::plugin_admission::PluginAdmission::current().allow_copy_for_test(PROBE_ID, &slot);
    h.app.registries = crate::app::registry_views::RegistryViews::new_with_global(&plugins);
    let owner = open_by_id(&mut h, PROBE_ID, &workspace).expect("the install opens");
    assert_eq!(python_read(&mut h, owner, 1, Same), Reached::Ask);
    decide_read_ask(ApprovalChoice::Always);
    assert_eq!(python_read(&mut h, owner, 1, Same), Reached::Completed);
    h.app.close_pane_by_id(owner);
    h.run_frames(1);
    crate::cli::install_host::uninstall_one(PROBE_ID, &plugins).unwrap();

    let copy = write_probe(Runtime::Python, checkout.path(), "dev", PROBE_ID, Same);
    h.trust_plugin_folder(checkout.path());
    let pane = open_over_wire(&mut h, &copy, Some(&workspace)).expect("the copy opens");
    assert_runs(&mut h, pane, &copy, Same);
    assert_eq!(
        python_read(&mut h, pane, 1, Same),
        Reached::Ask,
        "the copy inherited the uninstalled plugin's grant"
    );
}

/// Ids differing only in case are different principals in the grant store
/// (macOS folds them only for the `plugins/<id>` slot).
#[test]
fn case_variant_ids_do_not_share_grants() {
    let mut h = crate::testing::HostHarness::new();
    let granted = tempfile::tempdir().unwrap();
    let granted_root = granted.path().canonicalize().unwrap();
    std::fs::write(granted_root.join("probe.bin"), GRANTED_BYTES).unwrap();
    let (lower_parent, upper_parent) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let lower = write_probe(Runtime::Python, lower_parent.path(), "a", PROBE_ID, Same);
    let upper_id = PROBE_ID.to_uppercase();
    let upper = write_probe(Runtime::Python, upper_parent.path(), "b", &upper_id, Same);
    h.trust_plugin_folder(lower_parent.path());
    h.trust_plugin_folder(upper_parent.path());

    let pane = open_over_wire(&mut h, &lower, Some(&granted_root)).expect("the lower id opens");
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Ask);
    decide_read_ask(ApprovalChoice::Always);
    assert_eq!(python_read(&mut h, pane, 1, Same), Reached::Completed);
    h.app.close_pane_by_id(pane);
    h.run_frames(1);

    let pane = open_over_wire(&mut h, &upper, Some(&granted_root)).expect("the upper id opens");
    assert_eq!(
        python_read(&mut h, pane, 1, Same),
        Reached::Ask,
        "a case-variant id used the other id's grant"
    );
}
