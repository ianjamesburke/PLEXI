//! Per-pane service for `cli_operation` effects: validation, admission through
//! the permission monitor, parking while a human decides, and bounded launch.
//!
//! One request, one reply. Every reply is a `cli_operation_result` message that
//! echoes the request id, either `ok` with bounded data or a typed failure. No
//! failure path launches a program, and every launch path passes through
//! [`CliOpService::admit_and_launch`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::app::cli_operation::{hex, ArgError, CliOperationDecl, OperationMode, OutputFormat};
use crate::broker::gate::{Admission, AdmitRequest, ApprovalChoice, PermissionMonitor};
use crate::broker::{ActorScope, TargetType};

use super::exec::{
    self, Completion, ExecError, LaunchSpec, Limits, Outcome, RunningOperation, Wake,
};

/// Requests one pane may have parked or running at once.
pub const MAX_OUTSTANDING_PER_PANE: usize = 2;
/// Programs running at once across every pane.
pub const MAX_RUNNING_GLOBAL: usize = 8;
/// How long an approval request waits for a human before the call fails.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const STDERR_IN_ERROR: usize = 512;
const MAX_REQUEST_ID_LEN: usize = 128;

static RUNNING_GLOBAL: AtomicUsize = AtomicUsize::new(0);

/// Typed failure codes a guest can match on.
pub mod code {
    pub const INVALID_REQUEST: &str = "invalid_request";
    pub const DISABLED: &str = "disabled";
    pub const CAPABILITY_MISSING: &str = "capability_missing";
    pub const BUSY: &str = "busy";
    pub const UNKNOWN_OPERATION: &str = "unknown_operation";
    pub const PACKAGE_INVALID: &str = "package_invalid";
    pub const INVALID_ARGUMENT: &str = "invalid_argument";
    pub const FLAG_LIKE_ARGUMENT: &str = "flag_like_argument";
    pub const EXECUTABLE_MISSING: &str = "executable_missing";
    pub const EXECUTABLE_MISMATCH: &str = "executable_mismatch";
    pub const DENIED: &str = "denied";
    pub const APPROVAL_TIMEOUT: &str = "approval_timeout";
    pub const AUDIT_FAILED: &str = "audit_failed";
    pub const LAUNCH_FAILED: &str = "launch_failed";
    pub const TIMEOUT: &str = "timeout";
    pub const OUTPUT_TOO_LARGE: &str = "output_too_large";
    pub const CANCELLED: &str = "cancelled";
    pub const NONZERO_EXIT: &str = "nonzero_exit";
    pub const BAD_OUTPUT: &str = "bad_output";
    pub const EXECUTABLE_NOT_SELF_CONTAINED: &str = "executable_not_self_contained";
}

/// What the host, never the guest, knows about the asking pane.
#[derive(Debug, Clone)]
pub struct PaneIdentity {
    pub plugin_id: String,
    pub plugin_dir: PathBuf,
    pub workspace_root: PathBuf,
    pub pane_id: u64,
    pub context_id: u64,
    /// Manifest membership of `cli.operations`. Necessary, never sufficient.
    pub has_capability: bool,
}

/// Host-owned configuration of one service call, injectable for tests.
pub struct Env<'a> {
    pub monitor: &'a Arc<PermissionMonitor>,
    pub search_dirs: &'a [PathBuf],
    pub seal_base: &'a Path,
    pub wake: &'a Wake,
    pub enabled: bool,
    pub experiment_message: &'a str,
    pub approval_timeout: Duration,
}

/// The package as it stands: its declared operations, content identity and
/// workspace. Read once per call and once per start.
struct Package {
    decls: Vec<CliOperationDecl>,
    digest: String,
    workspace: PathBuf,
}

/// One declared operation bound to the package and program as they are now.
/// Values play no part: a start ask and a call bind the same way.
struct Bound {
    decl: CliOperationDecl,
    identity: exec::ExecutableIdentity,
    binding: String,
    package_digest: String,
    workspace: PathBuf,
}

impl Bound {
    fn tool(&self) -> &'static str {
        match self.decl.authority.mode {
            OperationMode::Read => "cli.op.read",
            OperationMode::Mutate => "cli.op.mutate",
        }
    }

    fn resource(&self) -> String {
        format!("{}#{}", self.decl.id, self.binding)
    }
}

struct Admitted {
    bound: Bound,
    values: Map<String, Value>,
    argv_check: Vec<std::ffi::OsString>,
}

/// An ask this service filed when its plugin started.
struct StartAsk {
    pending_id: String,
    tool: &'static str,
    resource: String,
}

struct Running {
    op: RunningOperation,
    actor: String,
    decl: CliOperationDecl,
    call_id: String,
    grant_id: String,
    fingerprint: String,
    resource: String,
    _slot: RunningSlot,
}

/// Holds one unit of the global running budget.
struct RunningSlot;

impl RunningSlot {
    fn acquire() -> Option<Self> {
        let mut current = RUNNING_GLOBAL.load(Ordering::SeqCst);
        loop {
            if current >= MAX_RUNNING_GLOBAL {
                return None;
            }
            match RUNNING_GLOBAL.compare_exchange(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(Self),
                Err(seen) => current = seen,
            }
        }
    }
}

impl Drop for RunningSlot {
    fn drop(&mut self) {
        RUNNING_GLOBAL.fetch_sub(1, Ordering::SeqCst);
    }
}

enum Stage {
    Parked {
        pending_id: String,
        deadline: Instant,
    },
    Running(Box<Running>),
}

struct Entry {
    request_id: String,
    operation_id: String,
    values: Map<String, Value>,
    stage: Stage,
}

#[derive(Default)]
pub struct CliOpService {
    entries: Vec<Entry>,
    start_asks: Vec<StartAsk>,
    /// Start asks another instance on this pane id filed and owns. Its calls
    /// wait on them too; this service never retires them.
    borrowed: Vec<StartAsk>,
    /// Asks this service filed, the only ones it may retire. The broker hands
    /// an instance on the same pane id the open ask another instance filed;
    /// that ask stays its filer's.
    owned: std::collections::HashSet<String>,
    /// Where its asks live, kept from the first one filed so teardown can
    /// retire them without an `Env`.
    filed_in: Option<FiledIn>,
}

struct FiledIn {
    monitor: Arc<PermissionMonitor>,
    plugin_id: String,
    pane_id: u64,
}

/// The one host set of start-ask ids. The attention queue and the approval
/// keyboard read it to leave out "Allow once"; the broker knows nothing of it.
fn start_ask_ids() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    static IDS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    IDS.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Whether `pending_id` is an ask a plugin filed when it started.
pub(crate) fn is_start_ask(pending_id: &str) -> bool {
    start_ask_ids().contains(pending_id)
}

/// Every way a service goes away (pane close, overlay restore, relaunch,
/// exit) drops it, so teardown retires what it filed here, in one place.
impl Drop for CliOpService {
    fn drop(&mut self) {
        self.retire_all("its pane's service ended");
    }
}

fn principal(who: &PaneIdentity) -> crate::broker::principal::Principal {
    crate::broker::principal::Principal::plugin_in_pane(&who.plugin_id, who.pane_id)
}

fn failure(
    request_id: &str,
    operation_id: &str,
    error_code: &str,
    message: impl Into<String>,
) -> Value {
    let message = message.into();
    log::info!(
        "cli_ops: request={request_id} operation={operation_id} failed code={error_code}: {message}", request_id = crate::host::guest_text::shown(request_id), operation_id = crate::host::guest_text::shown(operation_id), message = crate::host::guest_text::bound_line(&message, crate::host::guest_text::MAX_LINE_CHARS).0
    );
    json!({
        "type": "cli_operation_result",
        "request_id": request_id,
        "operation_id": operation_id,
        "ok": false,
        "error_code": error_code,
        "error": message,
    })
}

fn success(request_id: &str, operation_id: &str, data: Value, bytes: usize) -> Value {
    log::info!(
        "cli_ops: request={request_id} operation={operation_id} ok bytes={bytes}",
        request_id = crate::host::guest_text::shown(request_id),
        operation_id = crate::host::guest_text::shown(operation_id)
    );
    json!({
        "type": "cli_operation_result",
        "request_id": request_id,
        "operation_id": operation_id,
        "ok": true,
        "data": data,
    })
}

fn exec_failure(error: &ExecError) -> (&'static str, String) {
    match error {
        ExecError::NotFound { .. } => (code::EXECUTABLE_MISSING, error.to_string()),
        ExecError::Refused { .. } | ExecError::ContentMismatch { .. } => {
            (code::EXECUTABLE_MISMATCH, error.to_string())
        }
        ExecError::Io { .. } => (code::LAUNCH_FAILED, error.to_string()),
    }
}

fn arg_failure(error: &ArgError) -> (&'static str, String) {
    match error {
        ArgError::FlagLike(_) => (code::FLAG_LIKE_ARGUMENT, error.to_string()),
        ArgError::Definition(_) => (code::PACKAGE_INVALID, error.to_string()),
        _ => (code::INVALID_ARGUMENT, error.to_string()),
    }
}

/// What filing at start did, one count per declared operation.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StartAsks {
    pub asked: usize,
    pub allowed: usize,
    pub waiting: usize,
    pub denied: usize,
    pub unavailable: usize,
}

impl CliOpService {
    /// File one ordinary ask for every declared operation with no standing
    /// answer, all in one pass, with no values: the same request a call makes
    /// apart from `"values": {}`. Gated as [`Self::submit`] is; a plugin that
    /// declares nothing hashes nothing. `Err` refuses every operation: the
    /// package cannot be read.
    pub fn ask_at_start(
        &mut self,
        who: &PaneIdentity,
        env: &Env<'_>,
    ) -> Result<StartAsks, (&'static str, String)> {
        if !env.enabled || !who.has_capability {
            return Ok(StartAsks::default());
        }
        let refused = |(code, message): &(&'static str, String)| {
            log::info!(
                "cli_ops: plugin={} refused its operations at start {code}: {}",
                crate::host::guest_text::shown(&who.plugin_id),
                crate::host::guest_text::bound_line(
                    message,
                    crate::host::guest_text::MAX_LINE_CHARS
                )
                .0
            )
        };
        let decls = match self.declared(who) {
            Err((code::CAPABILITY_MISSING, _)) => {
                log::info!(
                    "cli_ops: plugin={} asks nothing at start: its manifest no longer declares cli.operations",
                    crate::host::guest_text::shown(&who.plugin_id)
                );
                return Ok(StartAsks::default());
            }
            declared => declared.inspect_err(refused)?,
        };
        if decls.is_empty() {
            return Ok(StartAsks::default());
        }
        let package = self.package(who, decls).inspect_err(refused)?;
        let mut counts = StartAsks::default();
        for decl in &package.decls {
            let bound = match self.bind(env, &package, decl) {
                Ok(bound) => bound,
                Err((code, message)) => {
                    log::info!(
                        "cli_ops: plugin={} operation={} not asked at start {code}: {}",
                        crate::host::guest_text::shown(&who.plugin_id),
                        crate::host::guest_text::shown(&decl.id),
                        crate::host::guest_text::bound_line(
                            &message,
                            crate::host::guest_text::MAX_LINE_CHARS
                        )
                        .0
                    );
                    counts.unavailable += 1;
                    continue;
                }
            };
            let call_id = format!("cliop_start_{}", uuid::Uuid::new_v4().simple());
            match self.file(who, env, &call_id, &bound, &Map::new()) {
                Admission::Proceed { .. } => counts.allowed += 1,
                Admission::Denied { .. } => counts.denied += 1,
                // Already this service's start ask, or another instance on
                // this pane id filed it: it waits there.
                Admission::Required { pending_request_id }
                    if self
                        .start_asks
                        .iter()
                        .chain(&self.borrowed)
                        .any(|ask| ask.pending_id == pending_request_id) =>
                {
                    counts.waiting += 1
                }
                Admission::Required { pending_request_id }
                    if !self.owned.contains(&pending_request_id) =>
                {
                    self.borrowed.push(StartAsk {
                        pending_id: pending_request_id,
                        tool: bound.tool(),
                        resource: bound.resource(),
                    });
                    counts.waiting += 1
                }
                Admission::Required { pending_request_id } => {
                    start_ask_ids().insert(pending_request_id.clone());
                    self.start_asks.push(StartAsk {
                        pending_id: pending_request_id,
                        tool: bound.tool(),
                        resource: bound.resource(),
                    });
                    counts.asked += 1;
                }
            }
        }
        log::info!(
            "cli_ops: plugin={} asked {} operation(s) at start, {} already allowed, {} already waiting, {} denied, {} unavailable",
            crate::host::guest_text::shown(&who.plugin_id),
            counts.asked,
            counts.allowed,
            counts.waiting,
            counts.denied,
            counts.unavailable
        );
        Ok(counts)
    }

    /// Test hook: how many ask ids this service still owns.
    #[cfg(test)]
    pub(crate) fn owned_len_for_test(&self) -> usize {
        self.owned.len()
    }

    /// Whether any request or start ask is still this service's.
    pub fn holds_asks(&self) -> bool {
        !self.entries.is_empty() || !self.start_asks.is_empty()
    }

    pub fn has_work(&self) -> bool {
        !self.entries.is_empty()
    }

    /// Handle one `cli_operation` message. Returns replies to deliver now; a
    /// parked or running request replies later from [`Self::poll`].
    pub fn submit(&mut self, who: &PaneIdentity, env: &Env<'_>, message: &Value) -> Vec<Value> {
        let request_id = message
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let operation_id = message
            .get("operation_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if request_id.is_empty() || request_id.len() > MAX_REQUEST_ID_LEN {
            return vec![failure(
                request_id,
                operation_id,
                code::INVALID_REQUEST,
                "request_id must be 1-128 characters",
            )];
        }
        // The guest names an operation and typed values. Nothing else: an
        // executable, argv, environment, directory or shell text is refused
        // outright rather than ignored, so a bug cannot become authority.
        if let Some(obj) = message.as_object() {
            if let Some(extra) = obj.keys().find(|key| {
                !matches!(
                    key.as_str(),
                    "type" | "request_id" | "operation_id" | "values"
                )
            }) {
                return vec![failure(
                    request_id,
                    operation_id,
                    code::INVALID_REQUEST,
                    format!("'{extra}' is not accepted: a request carries only request_id, operation_id and values"),
                )];
            }
        }
        let Some(values) = message.get("values").and_then(Value::as_object) else {
            return vec![failure(
                request_id,
                operation_id,
                code::INVALID_REQUEST,
                "values must be an object",
            )];
        };
        if self
            .entries
            .iter()
            .any(|entry| entry.request_id == request_id)
        {
            return vec![failure(
                request_id,
                operation_id,
                code::INVALID_REQUEST,
                "request_id is already in flight",
            )];
        }
        if !env.enabled {
            return vec![failure(
                request_id,
                operation_id,
                code::DISABLED,
                env.experiment_message,
            )];
        }
        if !who.has_capability {
            return vec![failure(
                request_id,
                operation_id,
                code::CAPABILITY_MISSING,
                "missing capability cli.operations",
            )];
        }
        if self.entries.len() >= MAX_OUTSTANDING_PER_PANE {
            return vec![failure(
                request_id,
                operation_id,
                code::BUSY,
                format!("at most {MAX_OUTSTANDING_PER_PANE} operations may be pending or running per plugin"),
            )];
        }
        log::info!(
            "cli_ops: submit plugin={} request={request_id} operation={operation_id}",
            who.plugin_id,
            request_id = crate::host::guest_text::shown(request_id),
            operation_id = crate::host::guest_text::shown(operation_id)
        );
        let values = values.clone();
        match self.admit_and_launch(who, env, request_id, operation_id, &values) {
            Ok(Step::Park(pending_id)) => {
                self.entries.push(Entry {
                    request_id: request_id.to_string(),
                    operation_id: operation_id.to_string(),
                    values,
                    stage: Stage::Parked {
                        pending_id,
                        deadline: Instant::now() + env.approval_timeout,
                    },
                });
                Vec::new()
            }
            Ok(Step::Run(running)) => {
                self.entries.push(Entry {
                    request_id: request_id.to_string(),
                    operation_id: operation_id.to_string(),
                    values,
                    stage: Stage::Running(running),
                });
                Vec::new()
            }
            Err(reply) => vec![reply],
        }
    }

    /// Cancel one request. A parked request fails now; a running one is killed
    /// and replies `cancelled` from [`Self::poll`].
    pub fn cancel(&mut self, request_id: &str) -> Vec<Value> {
        let Some(index) = self.entries.iter().position(|e| e.request_id == request_id) else {
            log::info!(
                "cli_ops: cancel for unknown request={request_id} ignored",
                request_id = crate::host::guest_text::shown(request_id)
            );
            return Vec::new();
        };
        match &self.entries[index].stage {
            Stage::Running(running) => {
                running.op.cancel();
                Vec::new()
            }
            Stage::Parked { .. } => {
                let entry = self.entries.remove(index);
                let reply = failure(
                    &entry.request_id,
                    &entry.operation_id,
                    code::CANCELLED,
                    "cancelled before approval",
                );
                self.retire_asks(vec![entry], "cancelled");
                vec![reply]
            }
        }
    }

    /// Forget every request: the guest that issued them is gone (its runtime
    /// was relaunched, exited or failed). Running operations are killed with
    /// their entries, and every parked ask and start ask is retired.
    pub fn retire(&mut self, reason: &str) {
        self.retire_all(reason);
    }

    /// Retire every ask this service owns, parked calls' and start asks'.
    fn retire_all(&mut self, reason: &str) {
        let entries = std::mem::take(&mut self.entries);
        self.retire_asks(entries, reason);
        self.borrowed.clear();
        let starts = std::mem::take(&mut self.start_asks);
        if starts.is_empty() {
            return;
        }
        let ids: Vec<String> = {
            let mut set = start_ask_ids();
            starts
                .into_iter()
                .map(|ask| {
                    set.remove(&ask.pending_id);
                    ask.pending_id
                })
                .collect()
        };
        self.retire_owned(ids, "start", reason);
    }

    /// Retire `ids` in the broker. Only asks this service owns are touched.
    fn retire_owned(&mut self, ids: Vec<String>, kind: &str, reason: &str) {
        let ids: Vec<String> = ids.into_iter().filter(|id| self.owned.remove(id)).collect();
        let Some(filed) = self.filed_in.as_ref().filter(|_| !ids.is_empty()) else {
            return;
        };
        log::info!(
            "cli_ops: plugin={} pane={} retired {} {kind} ask(s): {reason}",
            crate::host::guest_text::shown(&filed.plugin_id),
            filed.pane_id,
            ids.len()
        );
        filed
            .monitor
            .records_for(&crate::broker::principal::Principal::plugin_in_pane(
                &filed.plugin_id,
                filed.pane_id,
            ))
            .retire_pending(&ids);
    }

    /// The one exit for entries whose request will never be decided (cancel,
    /// approval timeout, relaunch): retire each parked entry's broker ask, so
    /// no entry leaves an approvable ask behind. An ask another remaining
    /// entry still waits on stays open: the broker files one ask for identical
    /// requests from one pane. A start ask belongs to the start, not to the
    /// call parked on it, and stays open until [`Self::retire`].
    fn retire_asks(&mut self, left: Vec<Entry>, reason: &str) {
        let mut ids: Vec<String> = Vec::new();
        for entry in left {
            if let Stage::Parked { pending_id, .. } = entry.stage {
                let shared = self.entries.iter().any(|other| {
                    matches!(&other.stage, Stage::Parked { pending_id: id, .. } if *id == pending_id)
                }) || self.start_asks.iter().any(|ask| ask.pending_id == pending_id);
                if !shared && !ids.contains(&pending_id) {
                    ids.push(pending_id);
                }
            }
        }
        self.retire_owned(ids, "operation", reason);
    }

    /// Advance parked and running requests. Safe to call every pass.
    pub fn poll(&mut self, who: &PaneIdentity, env: &Env<'_>) -> Vec<Value> {
        let mut replies = Vec::new();
        let mut timed_out = Vec::new();
        let mut index = 0;
        while index < self.entries.len() {
            let finished = match &self.entries[index].stage {
                Stage::Running(running) => running.op.try_outcome().map(Resolved::Outcome),
                Stage::Parked {
                    pending_id,
                    deadline,
                } => match env
                    .monitor
                    .records_for(&crate::broker::principal::Principal::plugin_in_pane(
                        &who.plugin_id,
                        who.pane_id,
                    ))
                    .decision(pending_id)
                {
                    Some(ApprovalChoice::Deny | ApprovalChoice::DenyAlways) => {
                        Some(Resolved::Denied)
                    }
                    Some(_) => Some(Resolved::Decided),
                    None if Instant::now() >= *deadline => Some(Resolved::TimedOut),
                    None => None,
                },
            };
            let Some(resolved) = finished else {
                index += 1;
                continue;
            };
            let entry = self.entries.remove(index);
            match resolved {
                Resolved::Outcome(outcome) => {
                    if let Stage::Running(running) = entry.stage {
                        replies.push(finish(
                            env,
                            &entry.request_id,
                            &entry.operation_id,
                            *running,
                            outcome,
                        ));
                    }
                }
                Resolved::Denied => replies.push(failure(
                    &entry.request_id,
                    &entry.operation_id,
                    code::DENIED,
                    "the approval was denied",
                )),
                Resolved::TimedOut => {
                    replies.push(failure(
                        &entry.request_id,
                        &entry.operation_id,
                        code::APPROVAL_TIMEOUT,
                        "no decision was made in time",
                    ));
                    timed_out.push(entry);
                }
                Resolved::Decided => {
                    // The decision changes grants, not facts: re-derive every
                    // binding from the package and executable as they are now,
                    // so an approval can never cover a replaced program.
                    let next = match self.admit_and_launch(
                        who,
                        env,
                        &entry.request_id,
                        &entry.operation_id,
                        &entry.values,
                    ) {
                        Err(reply) => {
                            replies.push(reply);
                            None
                        }
                        Ok(Step::Park(pending_id)) => Some(Stage::Parked {
                            pending_id,
                            deadline: Instant::now() + env.approval_timeout,
                        }),
                        Ok(Step::Run(running)) => Some(Stage::Running(running)),
                    };
                    if let Some(stage) = next {
                        self.entries.insert(index, Entry { stage, ..entry });
                        index += 1;
                    }
                }
            }
        }
        self.retire_asks(timed_out, "approval timed out");
        // An answered ask needs no retiring: keep only ids still waited on.
        let waited: std::collections::HashSet<&str> = self
            .entries
            .iter()
            .filter_map(|entry| match &entry.stage {
                Stage::Parked { pending_id, .. } => Some(pending_id.as_str()),
                Stage::Running(_) => None,
            })
            .chain(self.start_asks.iter().map(|ask| ask.pending_id.as_str()))
            .collect();
        self.owned.retain(|id| waited.contains(id.as_str()));
        replies
    }

    /// The only path to a launch: validate, bind, admit, audit, consume, seal,
    /// verify, spawn. Each early return launches nothing.
    fn admit_and_launch(
        &mut self,
        who: &PaneIdentity,
        env: &Env<'_>,
        request_id: &str,
        operation_id: &str,
        values: &Map<String, Value>,
    ) -> Result<Step, Value> {
        let fail = |error_code: &str, message: String| {
            failure(request_id, operation_id, error_code, message)
        };
        let admitted = self
            .prepare(who, env, operation_id, values)
            .map_err(|(c, m)| fail(c, m))?;
        let resource = admitted.bound.resource();
        // The person is already being asked about this operation: wait on
        // that ask rather than file a second one beside it.
        if let Some(pending_id) = self.open_start_ask(who, env, &admitted.bound) {
            log::info!(
                "cli_ops: request={request_id} operation={operation_id} waits on its start ask pending={pending_id}",
                request_id = crate::host::guest_text::shown(request_id),
                operation_id = crate::host::guest_text::shown(operation_id)
            );
            return Ok(Step::Park(pending_id));
        }
        let call_id = format!("cliop_{request_id}_{}", uuid::Uuid::new_v4().simple());
        match self.file(who, env, &call_id, &admitted.bound, &admitted.values) {
            Admission::Denied { code: why } => Err(fail(
                code::DENIED,
                format!("denied by permission policy ({why})"),
            )),
            Admission::Required { pending_request_id } => {
                log::info!(
                    "cli_ops: request={request_id} operation={operation_id} awaiting approval pending={pending_request_id}", request_id = crate::host::guest_text::shown(request_id), operation_id = crate::host::guest_text::shown(operation_id)
                );
                Ok(Step::Park(pending_request_id))
            }
            Admission::Proceed {
                grant_id,
                fingerprint,
                ..
            } => {
                // Audit the use before anything runs; a failed audit write or a
                // revoked grant stops here.
                env.monitor
                    .note_use(
                        &crate::broker::principal::RecordOwner::stored(
                            crate::broker::ActorType::Plugin,
                            &who.plugin_id,
                        ),
                        &call_id,
                        &grant_id,
                        &fingerprint,
                        &resource,
                        "",
                    )
                    .map_err(|e| {
                        fail(
                            code::AUDIT_FAILED,
                            format!("approval could not be recorded: {e}"),
                        )
                    })?;
                // A one-shot grant is spent by admission, not by completion, so
                // no second request can ride it while the program runs.
                env.monitor.consume_once(&grant_id, None);
                let running = self.launch(who, env, &admitted).map_err(|(c, m)| {
                    let _ = env.monitor.note_outcome(
                        None,
                        &crate::broker::principal::RecordOwner::stored(
                            crate::broker::ActorType::Plugin,
                            &who.plugin_id,
                        ),
                        &call_id,
                        &grant_id,
                        &fingerprint,
                        &resource,
                        "",
                        "not_launched",
                        "",
                        "",
                    );
                    fail(c, m)
                })?;
                Ok(Step::Run(Box::new(Running {
                    op: running.0,
                    actor: who.plugin_id.clone(),
                    decl: admitted.bound.decl,
                    call_id,
                    grant_id,
                    fingerprint,
                    resource,
                    _slot: running.1,
                })))
            }
        }
    }

    /// The undecided start ask for `bound`, filed by this service or borrowed
    /// from another instance on this pane id. A standing answer given since
    /// (in a sibling pane, say) wins: the start ask's own request is admitted
    /// again, and on `Proceed` the ask is retired if owned and `None` lets
    /// the call admit itself. That admission reads grants only.
    fn open_start_ask(
        &mut self,
        who: &PaneIdentity,
        env: &Env<'_>,
        bound: &Bound,
    ) -> Option<String> {
        let (tool, resource) = (bound.tool(), bound.resource());
        let pending_id = {
            let records = env.monitor.records_for(&principal(who));
            self.start_asks
                .iter()
                .chain(&self.borrowed)
                .find(|ask| {
                    ask.tool == tool
                        && ask.resource == resource
                        && records.pending_id(&ask.pending_id).is_some()
                        && records.decision(&ask.pending_id).is_none()
                })
                .map(|ask| ask.pending_id.clone())?
        };
        let probe = format!("cliop_start_{}", uuid::Uuid::new_v4().simple());
        if !matches!(
            self.admit(who, env, &probe, bound, &Map::new()),
            Admission::Proceed { .. }
        ) {
            return Some(pending_id);
        }
        log::info!(
            "cli_ops: plugin={} operation={} is already allowed; its start ask pending={pending_id} gives way",
            crate::host::guest_text::shown(&who.plugin_id),
            crate::host::guest_text::shown(&bound.decl.id)
        );
        self.borrowed.retain(|ask| ask.pending_id != pending_id);
        if let Some(index) = self
            .start_asks
            .iter()
            .position(|ask| ask.pending_id == pending_id)
        {
            self.start_asks.remove(index);
            start_ask_ids().remove(&pending_id);
            self.retire_owned(vec![pending_id], "start", "already allowed");
        }
        None
    }

    /// [`Self::admit`], owning the ask when it is a new one. An ask that was
    /// already open and is not this service's belongs to the instance that
    /// filed it.
    fn file(
        &mut self,
        who: &PaneIdentity,
        env: &Env<'_>,
        call_id: &str,
        bound: &Bound,
        values: &Map<String, Value>,
    ) -> Admission {
        let open: std::collections::HashSet<String> = env
            .monitor
            .records_for(&principal(who))
            .pending()
            .into_iter()
            .map(|p| p.pending_request_id)
            .collect();
        let admission = self.admit(who, env, call_id, bound, values);
        if let Admission::Required { pending_request_id } = &admission {
            if !open.contains(pending_request_id) {
                self.owned.insert(pending_request_id.clone());
            }
            self.filed_in.get_or_insert_with(|| FiledIn {
                monitor: Arc::clone(env.monitor),
                plugin_id: who.plugin_id.clone(),
                pane_id: who.pane_id,
            });
        }
        admission
    }

    /// Admit one request for `bound` with `values`. A start ask and a call
    /// build it the same way; only the values and the call id differ.
    fn admit(
        &self,
        who: &PaneIdentity,
        env: &Env<'_>,
        call_id: &str,
        bound: &Bound,
        values: &Map<String, Value>,
    ) -> Admission {
        let (tool, resource) = (bound.tool(), bound.resource());
        let operation_id = bound.decl.id.as_str();
        let input = json!({
            "cli_operation_id": operation_id,
            "binding": resource,
            "values": values,
        })
        .to_string();
        let disclosure = Disclosure {
            plugin_id: &who.plugin_id,
            operation_id,
            mode: bound.decl.authority.mode,
            workspace: &bound.workspace,
            executable: &bound.identity.path,
            executable_sha256: &bound.identity.sha256,
            authority: &bound.decl.authority,
            changed_since_approval: env
                .monitor
                .records_for(&principal(who))
                .entries()
                .iter()
                .any(|entry| {
                    entry.kind == "allow"
                        && entry.actor_id == who.plugin_id
                        && entry.tool == tool
                        && entry.resource_id.as_deref().is_some_and(|id| {
                            id != resource && id.starts_with(&format!("{operation_id}#"))
                        })
                }),
        }
        .text();
        env.monitor.admit_cli_operation(
            AdmitRequest {
                call_id,
                tool,
                input_json: &input,
                principal: &principal(who),
                actor_scope: ActorScope::User,
                trust_origin: "host",
                workspace_root: &bound.workspace,
                context_id: who.context_id,
                package_id: &bound.package_digest,
                instance_id: who.pane_id,
                target_type: TargetType::CliOperation,
            },
            &disclosure,
        )
    }

    /// Everything checked before admission: the package, the binding, and
    /// this call's values.
    fn prepare(
        &self,
        who: &PaneIdentity,
        env: &Env<'_>,
        operation_id: &str,
        values: &Map<String, Value>,
    ) -> Result<Admitted, (&'static str, String)> {
        let decls = self.declared(who)?;
        let decl = decls
            .iter()
            .find(|d| d.id == operation_id)
            .cloned()
            .ok_or_else(|| {
                (
                    code::UNKNOWN_OPERATION,
                    format!("the package declares no operation '{operation_id}'"),
                )
            })?;
        // The request is checked against its declaration before the package
        // is hashed.
        let argv_check = decl.build_argv(values).map_err(|e| arg_failure(&e))?;
        let package = self.package(who, decls)?;
        let bound = self.bind(env, &package, &decl)?;
        Ok(Admitted {
            bound,
            values: values.clone(),
            argv_check,
        })
    }

    /// The declared operations as they are now, after every check short of
    /// hashing: plugin identity, definition and install state.
    fn declared(
        &self,
        who: &PaneIdentity,
    ) -> Result<Vec<CliOperationDecl>, (&'static str, String)> {
        if !super::plugin_id_is_path_safe(&who.plugin_id) {
            return Err((
                code::PACKAGE_INVALID,
                format!(
                    "plugin id '{}' cannot name a private directory",
                    who.plugin_id
                ),
            ));
        }
        let manifest_path = who.plugin_dir.join("manifest.toml");
        let raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
            (
                code::PACKAGE_INVALID,
                format!("cannot read {}: {e}", manifest_path.display()),
            )
        })?;
        let manifest: crate::app::registry::PluginManifest = toml::from_str(&raw).map_err(|e| {
            (
                code::PACKAGE_INVALID,
                format!("manifest.toml does not parse: {e}"),
            )
        })?;
        crate::app::cli_operation::validate_all(&manifest.cli_operations)
            .map_err(|e| (code::PACKAGE_INVALID, e.to_string()))?;
        if manifest.plugin.id != who.plugin_id {
            return Err((
                code::PACKAGE_INVALID,
                format!(
                    "package declares plugin id '{}' but the pane runs '{}'",
                    manifest.plugin.id, who.plugin_id
                ),
            ));
        }
        // The running pane's capability snapshot is necessary; the manifest
        // as it is now must still declare the capability too.
        if !manifest
            .plugin
            .capabilities
            .capabilities
            .iter()
            .any(|c| c == crate::app::permissions::Capability::CliOperations.as_str())
        {
            return Err((
                code::CAPABILITY_MISSING,
                "the manifest no longer declares capability cli.operations".to_string(),
            ));
        }
        if is_registry_install(&who.plugin_dir)
            && !who
                .plugin_dir
                .join(crate::app::package::INSTALL_COMPLETE_MARKER)
                .is_file()
        {
            return Err((
                code::PACKAGE_INVALID,
                "the installed package is incomplete or its update was interrupted; reinstall it"
                    .to_string(),
            ));
        }
        Ok(manifest.cli_operations)
    }

    /// The package `decls` came from, with its content digest and workspace.
    fn package(
        &self,
        who: &PaneIdentity,
        decls: Vec<CliOperationDecl>,
    ) -> Result<Package, (&'static str, String)> {
        let digest = crate::app::package::content_digest(&who.plugin_dir)
            .map_err(|e| (code::PACKAGE_INVALID, e.to_string()))?;
        Ok(Package {
            decls,
            digest,
            workspace: crate::platform::path::canonical_or_self(&who.workspace_root),
        })
    }

    /// Bind one declared operation to the program as it is now.
    fn bind(
        &self,
        env: &Env<'_>,
        package: &Package,
        decl: &CliOperationDecl,
    ) -> Result<Bound, (&'static str, String)> {
        let path =
            exec::resolve(&decl.executable, env.search_dirs).map_err(|e| exec_failure(&e))?;
        let opened = exec::open_and_identify(&path).map_err(|e| exec_failure(&e))?;
        let identity = opened.identity.clone();
        drop(opened);
        let binding = binding_digest(&package.digest, &package.workspace, decl, &identity);
        Ok(Bound {
            decl: decl.clone(),
            identity,
            binding,
            package_digest: package.digest.clone(),
            workspace: package.workspace.clone(),
        })
    }

    /// Seal the approved bytes and start supervision. Values are validated a
    /// second time here, immediately before launch.
    fn launch(
        &self,
        who: &PaneIdentity,
        env: &Env<'_>,
        admitted: &Admitted,
    ) -> Result<(RunningOperation, RunningSlot), (&'static str, String)> {
        let argv = admitted
            .bound
            .decl
            .build_argv(&admitted.values)
            .map_err(|e| arg_failure(&e))?;
        if argv != admitted.argv_check {
            return Err((
                code::INVALID_ARGUMENT,
                "argument vector changed between admission and launch".into(),
            ));
        }
        let slot = RunningSlot::acquire().ok_or((
            code::BUSY,
            format!("{MAX_RUNNING_GLOBAL} operations are already running"),
        ))?;
        let opened =
            exec::open_and_identify(&admitted.bound.identity.path).map_err(|e| exec_failure(&e))?;
        let sealed = opened
            .seal(
                &env.seal_base.join(&who.plugin_id),
                &admitted.bound.identity.sha256,
            )
            .map_err(|e| exec_failure(&e))?;
        let spec = LaunchSpec {
            sealed,
            display_name: admitted
                .bound
                .decl
                .executable
                .rsplit('/')
                .next()
                .unwrap_or("program")
                .to_string(),
            argv,
            cwd: admitted.bound.workspace.clone(),
            env: exec::fixed_env(),
            limits: Limits {
                timeout: Duration::from_millis(admitted.bound.decl.timeout_ms),
                max_output: admitted.bound.decl.output.max_bytes,
            },
        };
        let op =
            exec::spawn_supervised(spec, Arc::clone(env.wake)).map_err(|e| exec_failure(&e))?;
        log::info!(
            "cli_ops: plugin={} operation={} launched exe={} sha256={}",
            who.plugin_id,
            admitted.bound.decl.id,
            admitted.bound.identity.path.display(),
            &admitted.bound.identity.sha256[..12]
        );
        Ok((op, slot))
    }
}

enum Step {
    Park(String),
    Run(Box<Running>),
}

enum Resolved {
    Outcome(Outcome),
    Denied,
    TimedOut,
    Decided,
}

fn is_registry_install(plugin_dir: &Path) -> bool {
    let plugins = crate::platform::path::canonical_or_self(&crate::app::registry::plugins_dir());
    crate::platform::path::canonical_or_self(plugin_dir).starts_with(plugins)
}

/// SHA-256 over the canonical JSON of everything an approval binds.
fn binding_digest(
    package_digest: &str,
    workspace: &Path,
    decl: &CliOperationDecl,
    identity: &exec::ExecutableIdentity,
) -> String {
    let canonical = json!({
        "package": package_digest,
        "workspace": workspace.display().to_string(),
        "definition": decl.definition_hash(),
        "mode": decl.authority.mode,
        "executable_path": identity.path.display().to_string(),
        "executable_sha256": identity.sha256,
    });
    hex(&Sha256::digest(canonical.to_string().as_bytes()))
}

/// What the approval surface shows. Built once, from host-verified facts, so
/// the seeded scene and the live prompt cannot drift apart.
pub struct Disclosure<'a> {
    pub plugin_id: &'a str,
    pub operation_id: &'a str,
    pub mode: OperationMode,
    pub workspace: &'a Path,
    pub executable: &'a Path,
    pub executable_sha256: &'a str,
    pub authority: &'a crate::app::cli_operation::AuthorityDecl,
    /// This operation was approved before and something it was approved against
    /// (program, plugin package or definition) is different now.
    pub changed_since_approval: bool,
}

impl Disclosure<'_> {
    /// The plugin id is a claim by the package, not proof of what the program
    /// does, and the native program is not confined by anything declared here.
    pub fn text(&self) -> String {
        let scopes = |items: &[String]| {
            if items.is_empty() {
                "none".to_string()
            } else {
                items.join(", ")
            }
        };
        let changed = if self.changed_since_approval {
            "CHANGED SINCE YOU APPROVED THIS: the program, the plugin package or the operation definition is different. "
        } else {
            ""
        };
        format!(
            "{changed}App \"{plugin}\" (name is self-declared) asks to run operation \"{op}\" ({mode}) in workspace {ws}. \
             Program: {exe} (sha256 {sha}). It declares: read {read}; write {write}; network {net}. \
             This runs a native program with your user account's full authority. Plexi does not confine it, \
             and the declaration above is not enforced.",
            changed = changed,
            plugin = self.plugin_id,
            op = self.operation_id,
            mode = match self.mode {
                OperationMode::Read => "read",
                OperationMode::Mutate => "changes data",
            },
            ws = self.workspace.display(),
            exe = self.executable.display(),
            sha = &self.executable_sha256[..self.executable_sha256.len().min(12)],
            read = scopes(&self.authority.fs_read),
            write = scopes(&self.authority.fs_write),
            net = scopes(&self.authority.net_hosts),
        )
    }
}

/// Turn a finished process into the guest's reply and the audit outcome.
fn finish(
    env: &Env<'_>,
    request_id: &str,
    operation_id: &str,
    running: Running,
    outcome: Outcome,
) -> Value {
    let (decision, reply) = match &outcome.completion {
        Completion::Exited(0) => match parse_output(&running.decl, &outcome.stdout) {
            Ok(data) => (
                "ok",
                success(request_id, operation_id, data, outcome.stdout.len()),
            ),
            Err(message) => (
                "bad_output",
                failure(request_id, operation_id, code::BAD_OUTPUT, message),
            ),
        },
        Completion::Exited(_) | Completion::Signaled(_) if relocation_failure(&outcome.stderr) => (
            "not_self_contained",
            failure(
                request_id,
                operation_id,
                code::EXECUTABLE_NOT_SELF_CONTAINED,
                "the program loads libraries relative to its own location (@executable_path, @loader_path or @rpath). \
                 Operations run a verified private copy, so only self-contained programs are supported",
            ),
        ),
        Completion::Exited(status) => {
            let tail: String = outcome.stderr.chars().take(STDERR_IN_ERROR).collect();
            let mut reply = failure(
                request_id,
                operation_id,
                code::NONZERO_EXIT,
                format!("exited with status {status}: {}", tail.trim()),
            );
            reply["exit_code"] = json!(status);
            reply["stderr"] = json!(tail.trim());
            // Real CLIs report structured errors on stdout. It is held to the
            // same bound (enforced while reading) and the same format check as
            // a success; text that does not parse is never surfaced as data.
            match parse_output(&running.decl, &outcome.stdout) {
                Ok(data) if !outcome.stdout.is_empty() => {
                    reply["data"] = data;
                    reply["data_available"] = json!(true);
                }
                _ => reply["data_available"] = json!(false),
            }
            ("nonzero_exit", reply)
        }
        Completion::Signaled(signal) => (
            "signaled",
            failure(
                request_id,
                operation_id,
                code::LAUNCH_FAILED,
                format!("ended by signal {signal}"),
            ),
        ),
        Completion::TimedOut => (
            "timeout",
            failure(
                request_id,
                operation_id,
                code::TIMEOUT,
                format!("exceeded {} ms", running.decl.timeout_ms),
            ),
        ),
        Completion::OutputTooLarge => (
            "output_too_large",
            failure(
                request_id,
                operation_id,
                code::OUTPUT_TOO_LARGE,
                format!("output exceeded {} bytes", running.decl.output.max_bytes),
            ),
        ),
        Completion::Cancelled => (
            "cancelled",
            failure(request_id, operation_id, code::CANCELLED, "cancelled"),
        ),
        Completion::Failed(message) => (
            "run_failed",
            failure(request_id, operation_id, code::LAUNCH_FAILED, message.clone()),
        ),
    };
    if let Err(error) = env.monitor.note_outcome(
        None,
        &crate::broker::principal::RecordOwner::stored(
            crate::broker::ActorType::Plugin,
            &running.actor,
        ),
        &running.call_id,
        &running.grant_id,
        &running.fingerprint,
        &running.resource,
        "",
        decision,
        "",
        "",
    ) {
        log::error!(
            "cli_ops: request={request_id} outcome audit failed: {error}",
            request_id = crate::host::guest_text::shown(request_id)
        );
    }
    reply
}

/// dyld's failure to find a library named relative to the program's own
/// location, which a copy in the private directory cannot satisfy.
fn relocation_failure(stderr: &str) -> bool {
    stderr.contains("Library not loaded")
        && ["@executable_path", "@loader_path", "@rpath"]
            .iter()
            .any(|marker| stderr.contains(marker))
}

fn parse_output(decl: &CliOperationDecl, stdout: &[u8]) -> Result<Value, String> {
    match decl.output.format {
        OutputFormat::Json => serde_json::from_slice::<Value>(stdout)
            .map_err(|e| format!("output is not valid JSON: {e}")),
        OutputFormat::Text => Ok(Value::String(String::from_utf8_lossy(stdout).into_owned())),
    }
}
