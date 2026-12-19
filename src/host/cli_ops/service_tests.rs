//! Host-side proof of the approved-operation contract. Every refusal asserts the
//! fixture CLI never started: its marker file is absent from the workspace.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::exec::Wake;
use super::fixture;
use super::service::*;
use crate::broker::gate::{ApprovalChoice, PermissionMonitor};

const MANIFEST: &str = r#"schema_version = 2

[[cli_operation]]
id = "fixture.echo"
executable = "fixturecli"
argv = ["echo", "{word}"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"
[cli_operation.slots.word]
type = "string"
max_len = 32

[[cli_operation]]
id = "fixture.set"
executable = "fixturecli"
argv = ["echo", "--priority={priority}", "--", "{task}"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "mutate"
fs_write = ["workspace"]
[cli_operation.slots.priority]
type = "enum"
values = ["p0", "p1"]
[cli_operation.slots.task]
type = "string"
max_len = 32

[[cli_operation]]
id = "fixture.slow"
executable = "fixturecli"
argv = ["sleep", "{ms}"]
timeout_ms = 400
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"
[cli_operation.slots.ms]
type = "int"
min = 0
max = 60000

[[cli_operation]]
id = "fixture.long"
executable = "fixturecli"
argv = ["sleep", "{ms}"]
timeout_ms = 60000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"
[cli_operation.slots.ms]
type = "int"
min = 0
max = 60000

[[cli_operation]]
id = "fixture.spray"
executable = "fixturecli"
argv = ["spray", "{n}"]
timeout_ms = 10000
[cli_operation.output]
format = "text"
max_bytes = 2048
[cli_operation.authority]
mode = "read"
[cli_operation.slots.n]
type = "int"
min = 0
max = 10000000

[[cli_operation]]
id = "fixture.badjson"
executable = "fixturecli"
argv = ["text"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"

[[cli_operation]]
id = "fixture.exit"
executable = "fixturecli"
argv = ["exit", "{code}"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"
[cli_operation.slots.code]
type = "int"
min = 0
max = 255

[[cli_operation]]
id = "fixture.read"
executable = "fixturecli"
argv = ["read", "{path}"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"
fs_read = ["workspace"]
[cli_operation.slots.path]
type = "string"
max_len = 512

[[cli_operation]]
id = "fixture.children"
executable = "fixturecli"
argv = ["spawn-child"]
timeout_ms = 60000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"

[[cli_operation]]
id = "fixture.dyld"
executable = "fixturecli"
argv = ["fake-dyld"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"

[[cli_operation]]
id = "fixture.failjson"
executable = "fixturecli"
argv = ["fail-json"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 2048
[cli_operation.authority]
mode = "read"

[[cli_operation]]
id = "fixture.failtext"
executable = "fixturecli"
argv = ["fail-text"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 2048
[cli_operation.authority]
mode = "read"

[[cli_operation]]
id = "fixture.failspray"
executable = "fixturecli"
argv = ["fail-spray"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 2048
[cli_operation.authority]
mode = "read"

[[cli_operation]]
id = "fixture.failplain"
executable = "fixturecli"
argv = ["fail-text"]
timeout_ms = 10000
[cli_operation.output]
format = "text"
max_bytes = 2048
[cli_operation.authority]
mode = "read"

[[cli_operation]]
id = "fixture.script"
executable = "scriptcli"
argv = ["echo"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"

[plugin]
id = "ops-app"
name = "Ops App"
version = "0.1.0"
description = "approved operation fixture"

[plugin.capabilities]
capabilities = ["cli.operations"]

[runtime]
kind = "python"
entry = "main.py"

[[contributes.views]]
id = "ops-app.main"
default = true
"#;

struct Rig {
    root: tempfile::TempDir,
    profile: tempfile::TempDir,
    plugin_dir: PathBuf,
    workspace: PathBuf,
    bin: PathBuf,
    seal_base: PathBuf,
    monitor: Arc<PermissionMonitor>,
    service: CliOpService,
    who: PaneIdentity,
    enabled: bool,
    _profile_guard: Option<crate::config::TestProfileDirGuard>,
}

fn wake() -> Wake {
    Arc::new(|| {})
}

impl Rig {
    fn package(dir: &std::path::Path) -> String {
        let (digest, _) = crate::app::package::image_digest(dir).unwrap();
        crate::host::plugin_admission::tree_key(&digest, &dir.canonicalize().unwrap())
    }

    fn reload(&mut self) {
        self.retire();
        self.who.plugin_dir = self.plugin_dir.clone();
        self.who.package = Self::package(&self.plugin_dir);
    }

    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let plugin_dir = root.path().join("app");
        let workspace = root.path().join("ws");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(plugin_dir.join("manifest.toml"), MANIFEST).unwrap();
        std::fs::write(plugin_dir.join("main.py"), "# entry\n").unwrap();
        let bin = fixture::install("a", &root.path().join("bin/fixturecli"));
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let who = PaneIdentity {
            plugin_id: "ops-app".into(),
            plugin_dir: plugin_dir.clone(),
            package: Self::package(&plugin_dir),
            workspace_root: workspace.clone(),
            pane_id: 4,
            context_id: 9,
            has_capability: true,
        };
        Self {
            seal_base: root.path().join("sealed"),
            root,
            profile,
            plugin_dir,
            workspace,
            bin,
            monitor,
            service: CliOpService::default(),
            who,
            enabled: true,
            _profile_guard: None,
        }
    }

    /// A rig whose plugin was put in place by the real installer, so it lives in
    /// the registry's plugins directory with an install-complete marker.
    fn installed() -> Self {
        let mut rig = Self::new();
        rig._profile_guard = Some(crate::config::set_test_profile_dir(
            rig.profile.path().to_path_buf(),
        ));
        rig.install_from(&rig.plugin_dir.clone());
        rig.plugin_dir = crate::app::registry::plugins_dir().join("ops-app");
        rig.reload();
        rig
    }

    fn install_from(&self, source: &std::path::Path) -> i32 {
        crate::cli::plugin::plugin_install_with_pin(
            &source.to_string_lossy(),
            None,
            crate::cli::plugin::InstallConfirm::PreApproved,
            true,
        )
    }

    fn search(&self) -> Vec<PathBuf> {
        vec![self.bin.parent().unwrap().to_path_buf()]
    }

    /// Run `f` with this rig's host-owned service environment.
    fn with_env<R>(
        &mut self,
        f: impl FnOnce(&mut CliOpService, &PaneIdentity, &Env<'_>) -> R,
    ) -> R {
        let search = self.search();
        let w = wake();
        let message_text = if self.enabled {
            ""
        } else {
            "cli_operations is an experiment"
        };
        let env = Env {
            monitor: &self.monitor,
            search_dirs: &search,
            seal_base: &self.seal_base,
            wake: &w,
            enabled: self.enabled,
            experiment_message: message_text,
        };
        f(&mut self.service, &self.who, &env)
    }

    fn submit_raw(&mut self, message: Value) -> Vec<Value> {
        self.with_env(|service, who, env| service.submit(who, env, &message))
    }

    fn submit(&mut self, request: &str, operation: &str, values: Value) -> Vec<Value> {
        self.submit_raw(json!({
            "type": "cli_operation",
            "request_id": request,
            "operation_id": operation,
            "values": values,
        }))
    }

    fn poll(&mut self) -> Vec<Value> {
        self.with_env(|service, who, env| service.poll(who, env))
    }

    fn cancel(&mut self, request: &str) -> Vec<Value> {
        self.with_env(|service, who, env| service.cancel(who, env, request))
    }

    /// What a runtime relaunch does to the pane's service.
    fn retire(&mut self) {
        self.with_env(|service, who, env| service.retire(who, env, "test"));
    }

    /// The asked operation is no longer approvable: its ask is gone, it is
    /// closed as retired, and approving it fails.
    fn assert_retired(&self, id: &str) {
        assert!(
            self.monitor.host_records().pending_id(id).is_none(),
            "ask {id} is gone"
        );
        assert_eq!(
            self.monitor
                .host_records()
                .question(id)
                .and_then(|r| r.resolution),
            Some(crate::broker::gate::NeedsYouResolution::Retired)
        );
        assert!(
            self.monitor
                .approve_pending(id, ApprovalChoice::Once)
                .is_err(),
            "a retired ask cannot be approved"
        );
    }

    /// Poll until `n` replies arrived.
    fn replies(&mut self, n: usize) -> Vec<Value> {
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(20));
        let mut out = Vec::new();
        while out.len() < n {
            out.extend(self.poll());
            assert!(
                Instant::now() < deadline,
                "only {} of {n} replies: {out:?}",
                out.len()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        out
    }

    fn pending(&self) -> Vec<crate::broker::gate::PendingView> {
        self.monitor
            .host_records()
            .pending()
            .into_iter()
            .filter(|p| p.tool.starts_with("cli.op."))
            .collect()
    }

    fn decide(&self, choice: ApprovalChoice) -> String {
        let pending = self.pending();
        assert_eq!(
            pending.len(),
            1,
            "exactly one operation approval is open: {pending:?}"
        );
        let id = pending[0].pending_request_id.clone();
        self.monitor
            .approve_pending(&id, choice)
            .expect("decision applies");
        id
    }

    fn launches(&self) -> Vec<String> {
        fixture::launches(&self.workspace)
    }

    fn assert_not_launched(&self) {
        assert!(
            self.launches().is_empty(),
            "the program must not have started: {:?}",
            self.launches()
        );
    }

    /// Run one echo with a remembered grant; returns the reply.
    fn run_ok(&mut self, request: &str, word: &str) -> Value {
        assert!(self
            .submit(request, "fixture.echo", json!({"word": word}))
            .is_empty());
        self.replies(1).remove(0)
    }

    fn remember(&mut self, choice: ApprovalChoice) {
        assert!(self
            .submit("seed", "fixture.echo", json!({"word": "seed"}))
            .is_empty());
        self.decide(choice);
        let reply = self.replies(1).remove(0);
        assert_eq!(reply["ok"], true, "{reply}");
    }
}

fn code_of(reply: &Value) -> &str {
    reply["error_code"].as_str().unwrap_or("")
}

// ---- Done-When 1: correlated, bounded results and lifecycle ----

#[test]
fn approved_once_returns_a_correlated_result_and_the_disclosure_names_ambient_authority() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("req-1", "fixture.echo", json!({"word": "hi"}))
        .is_empty());
    let pending = rig.pending();
    assert_eq!(pending.len(), 1);
    let [crate::broker::ask::Scope::Run {
        resolved: Some(resolved),
        commands,
        declares: Some(_),
        ..
    }] = pending[0].ask.scopes.as_slice()
    else {
        panic!(
            "one Run scope with its program and declared claims: {:?}",
            pending[0].ask
        );
    };
    assert_eq!(resolved.path, rig.bin.canonicalize().unwrap());
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert!(
        commands[0].argv.iter().any(|arg| arg == "hi"),
        "{commands:?}"
    );
    assert_eq!(
        pending[0].workspace_root,
        rig.workspace.canonicalize().unwrap()
    );
    let text = pending[0].ask.lines().join("\n");
    for needle in ["not enforced", "Plexi does not sandbox", "(operation fixture.echo)"] {
        assert!(text.contains(needle), "the ask must say {needle}: {text}");
    }
    assert!(
        rig.launches().is_empty(),
        "nothing runs before the decision"
    );
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(reply["type"], "cli_operation_result");
    assert_eq!(reply["request_id"], "req-1");
    assert_eq!(reply["operation_id"], "fixture.echo");
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["data"]["argv"], json!(["hi"]));
    assert_eq!(rig.launches().len(), 1);
}

#[test]
fn timeout_output_limit_nonzero_and_bad_output_are_typed_and_bounded() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Session);
    // Remembered grants are per operation: approve each once more.
    for (op, values, expected) in [
        ("fixture.slow", json!({"ms": 30000}), "timeout"),
        ("fixture.spray", json!({"n": 5_000_000}), "output_too_large"),
        ("fixture.exit", json!({"code": 7}), "nonzero_exit"),
        ("fixture.badjson", json!({}), "bad_output"),
    ] {
        assert!(rig.submit("r", op, values).is_empty(), "{op}");
        rig.decide(ApprovalChoice::Session);
        let reply = rig.replies(1).remove(0);
        assert_eq!(code_of(&reply), expected, "{op}: {reply}");
        assert_eq!(reply["request_id"], "r");
    }
}

#[test]
fn concurrency_is_capped_per_plugin() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("a", "fixture.long", json!({"ms": 20000}))
        .is_empty());
    rig.decide(ApprovalChoice::Session);
    assert!(rig
        .submit("b", "fixture.long", json!({"ms": 20000}))
        .is_empty());
    let busy = rig.submit("c", "fixture.long", json!({"ms": 20000}));
    assert_eq!(busy.len(), 1);
    assert_eq!(code_of(&busy[0]), "busy");
    assert_eq!(busy[0]["request_id"], "c");
    // Free the running program so the test leaves nothing behind.
    rig.cancel("a");
    rig.cancel("b");
}

#[test]
fn cancel_kills_a_running_operation_and_fails_a_parked_one() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("run", "fixture.long", json!({"ms": 20000}))
        .is_empty());
    rig.decide(ApprovalChoice::Session);
    assert!(rig.cancel("nope").is_empty());
    // `run` is parked until the decision lands in a poll.
    let _ = rig.poll();
    assert!(rig.cancel("run").is_empty());
    let reply = rig.replies(1).remove(0);
    assert_eq!(code_of(&reply), "cancelled");

    assert!(rig
        .submit("wait", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    let asked = rig.pending()[0].pending_request_id.clone();
    let cancelled = rig.cancel("wait");
    assert_eq!(code_of(&cancelled[0]), "cancelled");
    let before = rig.launches().len();
    // Stint 1622: cancelling retires the ask, so nothing is left to approve.
    rig.assert_retired(&asked);
    assert!(
        rig.poll().is_empty(),
        "a cancelled request must not resurrect"
    );
    assert_eq!(rig.launches().len(), before);
}

/// Stint 1622: cancelling one of two identical requests keeps the ask they
/// share open for the other; the other still runs once approved.
#[test]
fn cancelling_one_of_two_identical_requests_keeps_their_shared_ask() {
    let mut rig = Rig::new();
    for request in ["one", "two"] {
        assert!(rig
            .submit(request, "fixture.echo", json!({"word": "same"}))
            .is_empty());
    }
    let pending = rig.pending();
    assert_eq!(pending.len(), 1, "identical requests share one ask");
    let shared = pending[0].pending_request_id.clone();
    assert_eq!(code_of(&rig.cancel("one")[0]), "cancelled");
    assert!(
        rig.monitor.host_records().pending_id(&shared).is_some(),
        "still open"
    );
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(reply["request_id"], "two", "{reply}");
    assert_eq!(reply["ok"], true, "{reply}");
}

/// Stint 1622: a relaunch retires every parked ask; approving one afterwards
/// fails and launches nothing.
#[test]
fn retire_retires_every_parked_ask() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("a", "fixture.echo", json!({"word": "a"}))
        .is_empty());
    assert!(rig
        .submit("b", "fixture.echo", json!({"word": "b"}))
        .is_empty());
    let asks: Vec<String> = rig
        .pending()
        .into_iter()
        .map(|p| p.pending_request_id)
        .collect();
    assert_eq!(asks.len(), 2);
    rig.retire();
    assert!(!rig.service.has_work());
    for ask in &asks {
        rig.assert_retired(ask);
    }
    assert!(rig.poll().is_empty());
    rig.assert_not_launched();
}

#[test]
fn closing_the_plugin_kills_every_process() {
    let mut rig = Rig::new();
    assert!(rig.submit("kids", "fixture.children", json!({})).is_empty());
    rig.decide(ApprovalChoice::Once);
    let _ = rig.poll();
    let pid_file = rig.workspace.join(".child-pid");
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    while !pid_file.exists() {
        assert!(Instant::now() < deadline, "fixture never started its child");
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "child must be alive before close"
    );
    drop(std::mem::take(&mut rig.service));
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(3));
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(
            Instant::now() < deadline,
            "grandchild {pid} survived plugin close"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Stint 1951: no clock ends a parked operation while its guest waits; only
/// a decision or the guest going away does.
#[test]
fn an_unanswered_approval_waits_for_the_person_however_long() {
    use crate::testing::approval_clock;
    approval_clock::assert_no_direct_clock(include_str!("service.rs"), &["submit", "poll"]);
    let mut rig = Rig::new();
    assert!(rig
        .submit("slow", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    let asked = rig.pending()[0].pending_request_id.clone();
    approval_clock::advance(&rig.monitor);
    for _ in 0..20 {
        assert!(rig.poll().is_empty(), "a parked operation never times out");
    }
    assert_eq!(rig.pending()[0].pending_request_id, asked);
    rig.assert_not_launched();
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(reply["ok"], true, "{reply}");
}

// ---- Done-When 2: zero-launch negatives ----

#[test]
fn a_first_ask_does_not_claim_a_change() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("f", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    assert!(!rig.pending()[0].ask.lines().join("\n").contains("CHANGED"));
}

#[test]
fn a_program_that_needs_its_own_directory_fails_with_a_readable_typed_error() {
    let mut rig = Rig::new();
    assert!(rig.submit("d", "fixture.dyld", json!({})).is_empty());
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(code_of(&reply), "executable_not_self_contained", "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("self-contained"));
}

#[test]
fn nonzero_exit_carries_structured_stdout_and_a_bounded_stderr_tail() {
    let mut rig = Rig::new();
    assert!(rig.submit("f", "fixture.failjson", json!({})).is_empty());
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(code_of(&reply), "nonzero_exit", "{reply}");
    assert_eq!(reply["exit_code"], 1);
    assert_eq!(reply["data_available"], true);
    assert_eq!(reply["data"]["error"], "priority_conflict");
    assert_eq!(reply["data"]["actual_priority"], "p2");
    assert_eq!(reply["stderr"], "conflict");
}

#[test]
fn nonzero_exit_never_surfaces_unparseable_stdout_as_data() {
    let mut rig = Rig::new();
    assert!(rig.submit("f", "fixture.failtext", json!({})).is_empty());
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(code_of(&reply), "nonzero_exit");
    assert_eq!(reply["data_available"], false);
    assert!(reply.get("data").is_none(), "{reply}");
    assert_eq!(reply["stderr"], "boom");
}

#[test]
fn nonzero_exit_text_operations_return_stdout_as_text() {
    let mut rig = Rig::new();
    assert!(rig.submit("f", "fixture.failplain", json!({})).is_empty());
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(code_of(&reply), "nonzero_exit");
    assert_eq!(reply["data_available"], true);
    assert_eq!(reply["data"], "this is not json\n");
}

#[test]
fn nonzero_exit_with_oversized_stdout_is_rejected_by_the_success_path_rule() {
    let mut rig = Rig::new();
    assert!(rig.submit("f", "fixture.failspray", json!({})).is_empty());
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(code_of(&reply), "output_too_large", "{reply}");
    assert!(reply.get("data").is_none());
}

#[test]
fn denial_launches_nothing() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("d", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    rig.decide(ApprovalChoice::Deny);
    let reply = rig.replies(1).remove(0);
    assert_eq!(code_of(&reply), "denied");
    rig.assert_not_launched();
}

#[test]
fn deny_always_blocks_later_calls_without_asking() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("d", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    rig.decide(ApprovalChoice::DenyAlways);
    assert_eq!(code_of(&rig.replies(1).remove(0)), "denied");
    let again = rig.submit("d2", "fixture.echo", json!({"word": "y"}));
    assert_eq!(code_of(&again[0]), "denied");
    assert!(rig.pending().is_empty());
    rig.assert_not_launched();
}

#[test]
fn malformed_and_flag_like_values_launch_nothing_and_ask_nothing() {
    let mut rig = Rig::new();
    for (op, values, expected) in [
        ("fixture.echo", json!({"word": ""}), "invalid_argument"),
        ("fixture.echo", json!({"word": 5}), "invalid_argument"),
        (
            "fixture.echo",
            json!({"word": "x".repeat(33)}),
            "invalid_argument",
        ),
        ("fixture.echo", json!({}), "invalid_argument"),
        (
            "fixture.echo",
            json!({"word": "x", "extra": "y"}),
            "invalid_argument",
        ),
        (
            "fixture.echo",
            json!({"word": "--version"}),
            "flag_like_argument",
        ),
        ("fixture.echo", json!({"word": "-rf"}), "flag_like_argument"),
        (
            "fixture.set",
            json!({"priority": "p9", "task": "1"}),
            "invalid_argument",
        ),
        ("fixture.slow", json!({"ms": 61000}), "invalid_argument"),
        ("fixture.slow", json!({"ms": "10"}), "invalid_argument"),
        ("fixture.missing", json!({}), "unknown_operation"),
    ] {
        let reply = rig.submit("m", op, values.clone());
        assert_eq!(reply.len(), 1, "{op} {values}");
        assert_eq!(code_of(&reply[0]), expected, "{op} {values}: {}", reply[0]);
    }
    assert!(
        rig.pending().is_empty(),
        "invalid input must never reach a human"
    );
    rig.assert_not_launched();
}

#[test]
fn flag_like_text_is_a_plain_operand_after_the_delimiter() {
    let mut rig = Rig::new();
    assert!(rig
        .submit(
            "s",
            "fixture.set",
            json!({"priority": "p0", "task": "--delete-all"})
        )
        .is_empty());
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(
        reply["data"]["argv"],
        json!(["--priority=p0", "--", "--delete-all"])
    );
}

#[test]
fn guest_supplied_executable_environment_directory_or_shell_is_refused() {
    let mut rig = Rig::new();
    for extra in [
        "executable",
        "env",
        "cwd",
        "argv",
        "shell",
        "command",
        "workspace",
    ] {
        let mut message = json!({
            "type": "cli_operation",
            "request_id": "g",
            "operation_id": "fixture.echo",
            "values": {"word": "x"},
        });
        message[extra] = json!("/bin/sh");
        let reply = rig.submit_raw(message);
        assert_eq!(
            code_of(&reply[0]),
            "invalid_request",
            "{extra}: {}",
            reply[0]
        );
    }
    let reply = rig
        .submit_raw(json!({"type": "cli_operation", "operation_id": "fixture.echo", "values": {}}));
    assert_eq!(code_of(&reply[0]), "invalid_request");
    let reply = rig.submit_raw(json!({"type": "cli_operation", "request_id": "v", "operation_id": "fixture.echo", "values": []}));
    assert_eq!(code_of(&reply[0]), "invalid_request");
    assert!(rig.pending().is_empty());
    rig.assert_not_launched();
}

#[test]
fn experiment_off_and_missing_capability_launch_nothing_and_probe_nothing() {
    let mut rig = Rig::new();
    rig.enabled = false;
    let reply = rig.submit("e", "fixture.echo", json!({"word": "x"}));
    assert_eq!(code_of(&reply[0]), "disabled");
    rig.enabled = true;
    rig.who.has_capability = false;
    let reply = rig.submit("c", "fixture.echo", json!({"word": "x"}));
    assert_eq!(code_of(&reply[0]), "capability_missing");
    assert!(rig.pending().is_empty());
    assert!(
        !rig.seal_base.exists(),
        "no copy may be made before admission"
    );
    rig.assert_not_launched();
}

#[test]
fn duplicate_request_ids_are_refused() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("same", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    let reply = rig.submit("same", "fixture.echo", json!({"word": "y"}));
    assert_eq!(code_of(&reply[0]), "invalid_request");
}

#[test]
fn script_executables_and_missing_programs_never_reach_a_human_or_launch() {
    let mut rig = Rig::new();
    let script = rig.bin.parent().unwrap().join("scriptcli");
    std::fs::write(&script, "#!/bin/sh\necho hi > marker-from-script\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let reply = rig.submit("s", "fixture.script", json!({}));
    assert_eq!(code_of(&reply[0]), "executable_mismatch", "{}", reply[0]);
    std::fs::remove_file(&rig.bin).unwrap();
    let reply = rig.submit("m", "fixture.echo", json!({"word": "x"}));
    assert_eq!(code_of(&reply[0]), "executable_missing", "{}", reply[0]);
    assert!(rig.pending().is_empty());
    assert!(!rig.workspace.join("marker-from-script").exists());
    rig.assert_not_launched();
}

#[test]
fn once_authorizes_exactly_one_invocation() {
    let mut rig = Rig::new();
    let first = rig.run_once_pair();
    assert_eq!(first["ok"], true);
    assert_eq!(rig.launches().len(), 1);
    // The same call again must ask again and must not run.
    assert!(rig
        .submit("second", "fixture.echo", json!({"word": "hi"}))
        .is_empty());
    assert_eq!(rig.pending().len(), 1, "a spent one-shot grant asks again");
    assert!(rig.poll().is_empty());
    assert_eq!(rig.launches().len(), 1);
}

impl Rig {
    fn run_once_pair(&mut self) -> Value {
        assert!(self
            .submit("first", "fixture.echo", json!({"word": "hi"}))
            .is_empty());
        self.decide(ApprovalChoice::Once);
        self.replies(1).remove(0)
    }
}

#[test]
fn two_requests_sharing_one_once_approval_run_only_one() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("one", "fixture.echo", json!({"word": "hi"}))
        .is_empty());
    assert!(rig
        .submit("two", "fixture.echo", json!({"word": "hi"}))
        .is_empty());
    assert_eq!(
        rig.pending().len(),
        1,
        "identical requests share one prompt"
    );
    rig.decide(ApprovalChoice::Once);
    let replies = rig.replies(1);
    assert_eq!(replies[0]["ok"], true);
    // The other request is asked again rather than riding the spent grant.
    let _ = rig.poll();
    assert_eq!(rig.launches().len(), 1);
    assert_eq!(rig.pending().len(), 1);
}

#[test]
fn remembered_consent_is_rechecked_on_every_call_and_revocation_blocks() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Session);
    let launched = rig.launches().len();
    assert_eq!(rig.run_ok("a", "one")["ok"], true);
    assert_eq!(rig.run_ok("b", "two")["ok"], true);
    assert!(rig.pending().is_empty(), "no prompt while remembered");
    assert_eq!(rig.launches().len(), launched + 2);

    let entry = rig
        .monitor
        .host_records()
        .entries()
        .into_iter()
        .find(|e| e.tool == "cli.op.read" && e.kind == "allow")
        .expect("remembered grant is listed in the Permissions inventory");
    assert!(rig
        .monitor
        .revoke_grant_id(&entry.id)
        .expect("revoke saved"));
    assert!(rig
        .submit("c", "fixture.echo", json!({"word": "three"}))
        .is_empty());
    assert_eq!(rig.pending().len(), 1, "revocation asks again");
    assert_eq!(
        rig.launches().len(),
        launched + 2,
        "revoked grant launched nothing"
    );
}

#[test]
fn read_consent_does_not_authorize_a_mutation() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Always);
    assert!(rig
        .submit("m", "fixture.set", json!({"priority": "p0", "task": "1"}))
        .is_empty());
    let pending = rig.pending();
    assert_eq!(pending[0].tool, "cli.op.mutate");
    let launched = rig.launches().len();
    assert!(rig.poll().is_empty());
    assert_eq!(rig.launches().len(), launched);
}

#[test]
fn workspace_substitution_asks_again_and_launches_nothing_there() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Always);
    let other = rig.root.path().join("other-ws");
    std::fs::create_dir_all(&other).unwrap();
    rig.who.workspace_root = other.clone();
    assert!(rig
        .submit("w", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    assert_eq!(rig.pending().len(), 1);
    assert!(rig.poll().is_empty());
    assert!(fixture::launches(&other).is_empty());
}

#[test]
fn a_running_guest_cannot_use_a_replacements_cli_definition() {
    let mut rig = Rig::new();
    let old_guest = rig.who.clone();
    let replacement = MANIFEST.replacen("timeout_ms = 10000", "timeout_ms = 20000", 1);
    std::fs::write(rig.plugin_dir.join("manifest.toml"), replacement).unwrap();

    let replies = rig.submit("stale", "fixture.echo", json!({"word": "x"}));
    assert_eq!(
        replies.len(),
        1,
        "a stale guest must be refused before asking"
    );
    assert_eq!(code_of(&replies[0]), code::PACKAGE_INVALID);
    assert!(replies[0]["error"].as_str().unwrap().contains("reload"));
    assert!(rig.pending().is_empty());
    rig.assert_not_launched();

    // Even after the replacement has a remembered approval, the older
    // guest cannot exercise it.
    rig.reload();
    rig.remember(ApprovalChoice::Always);
    rig.who = old_guest;
    let replies = rig.submit("old", "fixture.echo", json!({"word": "x"}));
    assert_eq!(code_of(&replies[0]), code::PACKAGE_INVALID);
    assert!(rig.pending().is_empty());
    assert_eq!(rig.launches().len(), 1);
}

#[test]
fn an_identical_copy_in_another_folder_needs_its_own_cli_approval() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Always);
    let copy = rig.root.path().join("copy");
    std::fs::create_dir(&copy).unwrap();
    for file in ["manifest.toml", "main.py"] {
        std::fs::copy(rig.plugin_dir.join(file), copy.join(file)).unwrap();
    }
    rig.plugin_dir = copy;
    rig.reload();
    assert!(rig
        .submit("copy", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    assert_eq!(rig.pending().len(), 1);
    assert_eq!(rig.launches().len(), 1, "only the original guest ran");
}

#[test]
fn a_parked_operation_refuses_a_package_edit_before_launch() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("parked", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    std::fs::write(rig.plugin_dir.join("main.py"), "# replacement\n").unwrap();
    rig.decide(ApprovalChoice::Once);

    let replies = rig.poll();
    assert_eq!(
        replies.len(),
        1,
        "the stale request must end without another ask"
    );
    assert_eq!(code_of(&replies[0]), code::PACKAGE_INVALID);
    assert!(rig.pending().is_empty());
    rig.assert_not_launched();
}

#[test]
fn package_content_change_requires_reapproval() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Always);
    let launched = rig.launches().len();
    std::fs::write(
        rig.plugin_dir.join("main.py"),
        "# entry\nprint('changed')\n",
    )
    .unwrap();
    rig.reload();
    assert!(rig
        .submit("p", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    assert_eq!(rig.pending().len(), 1, "changed package must ask again");
    assert!(rig.poll().is_empty());
    assert_eq!(rig.launches().len(), launched);
}

#[test]
fn operation_definition_change_requires_reapproval() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Always);
    let launched = rig.launches().len();
    // Widen only the declared timeout of the approved operation.
    let widened = MANIFEST.replacen("timeout_ms = 10000", "timeout_ms = 20000", 1);
    std::fs::write(rig.plugin_dir.join("manifest.toml"), widened).unwrap();
    rig.reload();
    assert!(rig
        .submit("d", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    assert_eq!(rig.pending().len(), 1, "changed definition must ask again");
    assert_eq!(rig.launches().len(), launched);
}

#[test]
fn executable_replacement_requires_reapproval_and_runs_neither_binary_unasked() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Always);
    let launched = rig.launches().len();
    fixture::install("b", &rig.bin);
    assert!(rig
        .submit("x", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    assert_eq!(rig.pending().len(), 1, "a replaced program must ask again");
    assert!(rig.poll().is_empty());
    assert_eq!(rig.launches().len(), launched);
    assert!(
        rig.launches().iter().all(|l| l.starts_with("a ")),
        "{:?}",
        rig.launches()
    );
}

#[test]
fn replacement_while_an_approval_is_open_cannot_inherit_that_approval() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("race", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    // The user is looking at the approval for program "a" when it is swapped.
    fixture::install("b", &rig.bin);
    rig.decide(ApprovalChoice::Once);
    assert!(
        rig.poll().is_empty(),
        "the decision was about a different program"
    );
    rig.assert_not_launched();
    let pending = rig.pending();
    assert_eq!(pending.len(), 1, "the new program needs its own decision");
    // Approving the new program runs the new program, by explicit consent.
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(reply["data"]["version"], "b");
}

#[test]
fn tampered_grant_file_does_not_authorize_after_restart() {
    let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Always);
    let launched = rig.launches().len();
    let binding_line = std::fs::read_to_string(rig.profile.path().join("grants.toml")).unwrap();
    assert!(binding_line.contains("cli.op.read"), "{binding_line}");
    // Widen the remembered grant to the mutate tool by editing the file.
    std::fs::write(
        rig.profile.path().join("grants.toml"),
        binding_line.replace("cli.op.read", "cli.op.mutate"),
    )
    .unwrap();
    rig.service = CliOpService::default();
    rig.monitor = PermissionMonitor::reload_for_test(rig.profile.path());
    assert!(rig
        .submit("t", "fixture.set", json!({"priority": "p0", "task": "1"}))
        .is_empty());
    assert!(
        !rig.pending().is_empty(),
        "an edited grant must not authorize; the mutate call must ask"
    );
    assert!(rig.poll().is_empty());
    assert_eq!(rig.launches().len(), launched);
}

#[test]
fn failed_grant_persistence_launches_nothing() {
    let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
    let profile = tempfile::tempdir().unwrap();
    {
        // A sealed profile, so an unreadable key makes the next save fail.
        let monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
        monitor.seed_grants_for_test([], crate::broker::gate::TestGrantSeed::Seal);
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
        crate::broker::integrity::mark_clean_shutdown(profile.path());
    }
    let mut rig = Rig::new();
    rig.monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
    let _denied = crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
    assert!(rig
        .submit("p", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    let id = rig.pending()[0].pending_request_id.clone();
    let error = rig
        .monitor
        .approve_pending(&id, ApprovalChoice::Always)
        .expect_err("an unreadable key cannot seal the grant");
    assert!(error.contains("grant was not saved"), "{error}");
    assert!(
        rig.poll().is_empty(),
        "no decision was recorded, so nothing is released"
    );
    rig.assert_not_launched();
}

#[test]
fn failed_audit_launches_nothing_and_does_not_spend_the_grant() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("a", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    rig.decide(ApprovalChoice::Once);
    rig.monitor.fail_audit(true);
    let reply = rig.replies(1).remove(0);
    rig.monitor.fail_audit(false);
    assert_eq!(code_of(&reply), "audit_failed", "{reply}");
    rig.assert_not_launched();
}

#[test]
fn always_survives_restart_and_session_does_not() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Always);
    rig.service = CliOpService::default();
    rig.monitor = PermissionMonitor::reload_for_test(rig.profile.path());
    assert_eq!(rig.run_ok("after", "restart")["ok"], true);
    assert!(rig.pending().is_empty());

    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Session);
    rig.service = CliOpService::default();
    rig.monitor = PermissionMonitor::reload_for_test(rig.profile.path());
    assert!(rig
        .submit("after", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    assert_eq!(
        rig.pending().len(),
        1,
        "a session grant does not survive restart"
    );
}

#[test]
fn consent_is_not_confinement() {
    // The grant authorizes an operation; it does not sandbox the program. A
    // read operation can read any file the user can, including outside the
    // workspace, and the approval says so.
    let mut rig = Rig::new();
    let outside = rig.root.path().join("outside-secret.txt");
    std::fs::write(&outside, "outside the workspace").unwrap();
    assert!(rig
        .submit(
            "r",
            "fixture.read",
            json!({"path": outside.to_str().unwrap()})
        )
        .is_empty());
    assert!(rig.pending()[0]
        .ask
        .lines()
        .join("\n")
        .contains("Plexi does not sandbox"));
    rig.decide(ApprovalChoice::Once);
    let reply = rig.replies(1).remove(0);
    assert_eq!(reply["data"]["content"], "outside the workspace", "{reply}");
}

// ---- Installer lifecycle: replacement and interruption fail closed ----

#[test]
fn an_installed_package_runs_and_a_missing_install_marker_fails_closed() {
    let mut rig = Rig::installed();
    assert!(rig
        .plugin_dir
        .join(crate::app::package::INSTALL_COMPLETE_MARKER)
        .is_file());
    assert_eq!(rig.run_once_pair()["ok"], true);
    let launched = rig.launches().len();
    // An interrupted or pre-marker install has no completion marker.
    std::fs::remove_file(
        rig.plugin_dir
            .join(crate::app::package::INSTALL_COMPLETE_MARKER),
    )
    .unwrap();
    let reply = rig.submit("m", "fixture.echo", json!({"word": "x"}));
    assert_eq!(code_of(&reply[0]), "package_invalid", "{}", reply[0]);
    assert!(reply[0]["error"].as_str().unwrap().contains("reinstall"));
    assert!(rig.pending().is_empty());
    assert_eq!(rig.launches().len(), launched);
}

#[test]
fn an_updated_package_asks_again_and_restored_content_matches_the_old_grant() {
    let mut rig = Rig::installed();
    rig.remember(ApprovalChoice::Always);
    let launched = rig.launches().len();

    // A new version arrives through the installer with changed content.
    let v2 = rig.root.path().join("v2");
    std::fs::create_dir_all(&v2).unwrap();
    std::fs::write(v2.join("manifest.toml"), MANIFEST).unwrap();
    std::fs::write(v2.join("main.py"), "# entry\nprint('v2')\n").unwrap();
    assert_eq!(rig.install_from(&v2), 0);
    rig.reload();
    assert!(rig
        .submit("u", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    assert_eq!(rig.pending().len(), 1, "an updated package must ask again");
    assert_eq!(
        rig.launches().len(),
        launched,
        "the update launched nothing unasked"
    );

    // Reinstalling the original bytes restores the identity the grant bound.
    let v1 = rig.root.path().join("v1");
    std::fs::create_dir_all(&v1).unwrap();
    std::fs::write(v1.join("manifest.toml"), MANIFEST).unwrap();
    std::fs::write(v1.join("main.py"), "# entry\n").unwrap();
    assert_eq!(rig.install_from(&v1), 0);
    rig.reload();
    assert_eq!(rig.run_ok("again", "ok")["ok"], true);
}

#[test]
fn an_interrupted_update_keeps_the_previous_install_and_its_grant() {
    use std::os::unix::fs::PermissionsExt;
    let mut rig = Rig::installed();
    rig.remember(ApprovalChoice::Always);
    let before = Rig::package(&rig.plugin_dir);

    let broken = rig.root.path().join("broken");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("manifest.toml"), MANIFEST).unwrap();
    std::fs::write(broken.join("main.py"), "# entry\nprint('new')\n").unwrap();
    let unreadable = broken.join("asset.bin");
    std::fs::write(&unreadable, "x").unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    let code = rig.install_from(&broken);
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(code, 1, "a copy that fails part way must fail the install");

    assert_eq!(
        Rig::package(&rig.plugin_dir),
        before,
        "the previous install is untouched"
    );
    assert!(rig
        .plugin_dir
        .join(crate::app::package::INSTALL_COMPLETE_MARKER)
        .is_file());
    let staging_root = crate::app::install_swap::staging_root();
    let leftovers = std::fs::read_dir(&staging_root)
        .map(|d| d.flatten().count())
        .unwrap_or(0);
    assert_eq!(leftovers, 0, "no half-copied tree may remain");
    // The previous install still serves its remembered grant.
    assert_eq!(rig.run_ok("still", "ok")["ok"], true);
}

#[test]
fn uninstalling_an_plugin_removes_its_sealed_program_copies_and_only_its_own() {
    let mut rig = Rig::installed();
    rig.seal_base = crate::host::cli_ops::seal_base();
    assert_eq!(rig.run_once_pair()["ok"], true);
    let mine = rig.seal_base.join("ops-app");
    assert!(mine.is_dir(), "the plugin has a sealed copy after a launch");
    let other = rig.seal_base.join("other-app/prog/abc");
    std::fs::create_dir_all(&other).unwrap();
    let target_root = rig.plugin_dir.parent().unwrap().to_path_buf();
    crate::cli::install_host::uninstall_one("ops-app", &target_root).unwrap();
    assert!(!rig.plugin_dir.exists());
    assert!(
        !mine.exists(),
        "uninstall must not leave executable copies behind"
    );
    assert!(other.exists(), "another plugin's copies are untouched");
}

#[test]
fn an_plugin_id_that_could_escape_its_directory_is_refused() {
    let mut rig = Rig::new();
    rig.who.plugin_id = "../escape".into();
    let reply = rig.submit("e", "fixture.echo", json!({"word": "x"}));
    assert_eq!(code_of(&reply[0]), "package_invalid", "{}", reply[0]);
    assert!(!crate::host::cli_ops::plugin_id_is_path_safe(".."));
    assert!(crate::host::cli_ops::plugin_id_is_path_safe(
        "stint-board.v2"
    ));
}
