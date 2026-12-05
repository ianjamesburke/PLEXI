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
    approval_timeout: Duration,
    _profile_guard: Option<crate::config::TestProfileDirGuard>,
}

fn wake() -> Wake {
    Arc::new(|| {})
}

impl Rig {
    fn new() -> Self {
        Self::with_manifest(MANIFEST)
    }

    fn with_manifest(manifest: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let plugin_dir = root.path().join("app");
        let workspace = root.path().join("ws");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        std::fs::write(plugin_dir.join("main.py"), "# entry\n").unwrap();
        let bin = fixture::install("a", &root.path().join("bin/fixturecli"));
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let who = PaneIdentity {
            plugin_id: "ops-app".into(),
            plugin_dir: plugin_dir.clone(),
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
            approval_timeout: Duration::from_secs(60),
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
        rig.who.plugin_dir = rig.plugin_dir.clone();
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
            approval_timeout: self.approval_timeout,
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
        self.service.cancel(request)
    }

    /// What a runtime relaunch does to the pane's service.
    fn retire(&mut self) {
        self.service.retire("runtime relaunched");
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
    let text = &pending[0].input_summary;
    for needle in [
        "ops-app",
        "fixture.echo",
        "full authority",
        "does not confine",
        "self-declared",
    ] {
        assert!(
            text.contains(needle),
            "disclosure must mention {needle}: {text}"
        );
    }
    assert!(
        text.contains(rig.workspace.canonicalize().unwrap().to_str().unwrap()),
        "{text}"
    );
    assert!(
        text.contains(rig.bin.canonicalize().unwrap().to_str().unwrap()),
        "{text}"
    );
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

#[test]
fn an_unanswered_approval_times_out_without_launching() {
    let mut rig = Rig::new();
    rig.approval_timeout = Duration::from_millis(50);
    assert!(rig
        .submit("slow", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    let asked = rig.pending()[0].pending_request_id.clone();
    std::thread::sleep(Duration::from_millis(80));
    let reply = rig.replies(1).remove(0);
    assert_eq!(code_of(&reply), "approval_timeout");
    // Stint 1622: the ask times out with the request.
    rig.assert_retired(&asked);
    rig.assert_not_launched();
}

// ---- Done-When 2: zero-launch negatives ----

#[test]
fn a_first_ask_does_not_claim_a_change() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("f", "fixture.echo", json!({"word": "x"}))
        .is_empty());
    assert!(!rig.pending()[0].input_summary.contains("CHANGED"));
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
fn package_content_change_requires_reapproval() {
    let mut rig = Rig::new();
    rig.remember(ApprovalChoice::Always);
    let launched = rig.launches().len();
    std::fs::write(
        rig.plugin_dir.join("main.py"),
        "# entry\nprint('changed')\n",
    )
    .unwrap();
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
        .input_summary
        .contains("does not confine it"));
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
    rig.service = CliOpService::default();
    assert_eq!(rig.run_ok("again", "ok")["ok"], true);
}

#[test]
fn an_interrupted_update_keeps_the_previous_install_and_its_grant() {
    use std::os::unix::fs::PermissionsExt;
    let mut rig = Rig::installed();
    rig.remember(ApprovalChoice::Always);
    let before = crate::app::package::content_digest(&rig.plugin_dir).unwrap();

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
        crate::app::package::content_digest(&rig.plugin_dir).unwrap(),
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

// ---- Stint 2044: a plugin's declared operations are asked for at start ----

/// Three operations that read and one that changes things.
const START_MANIFEST: &str = r#"schema_version = 2

[[cli_operation]]
id = "start.echo"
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
id = "start.list"
executable = "fixturecli"
argv = ["echo", "list"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"

[[cli_operation]]
id = "start.show"
executable = "fixturecli"
argv = ["echo", "show", "--", "{task}"]
timeout_ms = 10000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"
[cli_operation.slots.task]
type = "string"
max_len = 32

[[cli_operation]]
id = "start.set"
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

[plugin]
id = "ops-app"
name = "Ops App"
version = "0.1.0"
description = "operations asked for at start"

[plugin.capabilities]
capabilities = ["cli.operations"]

[runtime]
kind = "python"
entry = "main.py"

[[contributes.views]]
id = "ops-app.main"
default = true
"#;

impl Rig {
    fn ask_at_start(&mut self) -> Result<StartAsks, (&'static str, String)> {
        self.with_env(|service, who, env| service.ask_at_start(who, env))
    }

    /// The open ask for `operation`, filed at start or by a call.
    fn ask_for(&self, operation: &str) -> String {
        let prefix = format!("{operation}#");
        let found: Vec<String> = self
            .pending()
            .into_iter()
            .filter(|p| {
                p.resource_id
                    .as_deref()
                    .is_some_and(|r| r.starts_with(&prefix))
            })
            .map(|p| p.pending_request_id)
            .collect();
        assert_eq!(found.len(), 1, "one open ask for {operation}: {found:?}");
        found[0].clone()
    }

    fn is_open(&self, id: &str) -> bool {
        self.monitor.host_records().pending_id(id).is_some()
    }

    /// The standing allow row for `operation`.
    fn grant_row(&self, operation: &str) -> crate::broker::GrantRecord {
        let prefix = format!("{operation}#");
        let rows: Vec<_> = self
            .monitor
            .grant_store()
            .records()
            .iter()
            .filter(|row| {
                row.decision == crate::broker::Decision::Allow
                    && row
                        .resource_id
                        .as_deref()
                        .is_some_and(|r| r.starts_with(&prefix))
            })
            .cloned()
            .collect();
        assert_eq!(rows.len(), 1, "one allow row for {operation}: {rows:?}");
        rows[0].clone()
    }

    fn grant_audit(&self, grant_id: &str) -> crate::broker::gate::AuditFact {
        self.monitor
            .host_records()
            .audit()
            .into_iter()
            .find(|fact| fact.kind == "grant" && fact.grant_id == grant_id)
            .expect("the grant's audit row")
    }
}

#[test]
fn every_declared_operation_is_asked_for_together_at_start() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    let logs = crate::testing::test_log::capture();
    let filed = rig.ask_at_start().expect("asks filed at start");
    let pending = rig.pending();
    assert_eq!(
        pending.len(),
        4,
        "one ask per declared operation: {pending:?}"
    );
    let mut asked: Vec<(String, String)> = pending
        .iter()
        .map(|p| {
            let resource = p.resource_id.clone().unwrap_or_default();
            let operation = resource.split('#').next().unwrap_or_default().to_string();
            (operation, p.tool.clone())
        })
        .collect();
    asked.sort();
    assert_eq!(
        asked,
        [
            ("start.echo", "cli.op.read"),
            ("start.list", "cli.op.read"),
            ("start.set", "cli.op.mutate"),
            ("start.show", "cli.op.read"),
        ]
        .map(|(o, t)| (o.to_string(), t.to_string())),
        "each declared operation, asked once with its own mode"
    );
    for ask in &pending {
        assert!(is_start_ask(&ask.pending_request_id), "{ask:?}");
        assert_eq!(ask.instance_id, Some(4), "filed for this pane");
        assert!(ask.input_summary.contains("full authority"), "{ask:?}");
    }
    assert_eq!((filed.asked, filed.allowed), (4, 0));
    rig.assert_not_launched();
    assert!(
        logs.lines()
            .iter()
            .any(|l| l.contains("plugin=ops-app asked 4 operation(s) at start, 0 already allowed")),
        "{:?}",
        logs.lines()
    );
    // A second start of the same instance while they are open files nothing
    // new: the broker hands back the same asks.
    let again = rig.ask_at_start().unwrap();
    assert_eq!((again.asked, again.waiting), (0, 4));
    assert_eq!(rig.pending().len(), 4);
}

#[test]
fn a_thirty_day_answer_on_a_start_ask_writes_the_row_a_call_time_ask_writes() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    // The call-time ask, unchanged from alpha. The broker's clock is pinned so
    // each expiry can be checked to the second.
    let now = crate::platform::clock::now_secs() as i64;
    rig.monitor.set_now_for_test(now);
    assert!(rig
        .submit("call", "start.echo", json!({"word": "a"}))
        .is_empty());
    rig.decide(ApprovalChoice::Always);
    assert_eq!(rig.replies(1).remove(0)["ok"], true);
    let call_row = rig.grant_row("start.echo");
    let call_audit = rig.grant_audit(&call_row.grant_id);
    assert!(rig.monitor.revoke_grant_id(&call_row.grant_id).unwrap());

    rig.ask_at_start().unwrap();
    let id = rig.ask_for("start.echo");
    rig.monitor
        .approve_pending(&id, ApprovalChoice::Always)
        .unwrap();
    let start_row = rig.grant_row("start.echo");
    let start_audit = rig.grant_audit(&start_row.grant_id);
    // Both last exactly 30 days from the decision.
    for row in [&call_row, &start_row] {
        assert_eq!(
            row.expires_at,
            Some(now + crate::broker::gate::ALWAYS_TTL_SECS),
            "{row:?}"
        );
    }
    let same = |mut row: crate::broker::GrantRecord| {
        row.grant_id.clear();
        row.args_fingerprint.clear();
        row.created_at = 0;
        row
    };
    assert_eq!(same(start_row.clone()), same(call_row.clone()));
    assert!(start_row.args_unbound);
    let allow_rows = |rig: &Rig| {
        rig.monitor
            .grant_store()
            .records()
            .iter()
            .filter(|row| row.decision == crate::broker::Decision::Allow)
            .count()
    };
    assert_eq!(allow_rows(&rig), 1, "the start answer wrote one row");
    // Every audit field apart from the ids and the argument fingerprint.
    let fact = |fact: crate::broker::gate::AuditFact| {
        (
            fact.kind,
            fact.decision,
            fact.resource_id,
            format!("{:?}", fact.actor),
            fact.operation_id,
            fact.revision_before,
            fact.revision_after,
        )
    };
    assert_eq!(fact(start_audit), fact(call_audit));

    // A call from this pane, then from a second pane in the same workspace,
    // runs without asking.
    let before = rig.pending().len();
    assert_eq!(rig.run_echo("here", "x")["ok"], true, "this pane");
    let first = std::mem::take(&mut rig.service);
    rig.who.pane_id = 5;
    assert!(rig
        .submit("there", "start.echo", json!({"word": "y"}))
        .is_empty());
    assert_eq!(rig.replies(1).remove(0)["ok"], true, "a second pane");
    assert_eq!(rig.pending().len(), before, "neither call asked");
    // Another workspace asks.
    let other = rig.root.path().join("other-ws");
    std::fs::create_dir_all(&other).unwrap();
    rig.who.workspace_root = other.clone();
    assert!(rig
        .submit("elsewhere", "start.echo", json!({"word": "z"}))
        .is_empty());
    assert_eq!(rig.pending().len(), before + 1, "another workspace asks");
    assert!(fixture::launches(&other).is_empty());
    drop(first);
}

impl Rig {
    fn run_echo(&mut self, request: &str, word: &str) -> Value {
        assert!(self
            .submit(request, "start.echo", json!({"word": word}))
            .is_empty());
        self.replies(1).remove(0)
    }
}

#[test]
fn until_plexi_quits_on_a_start_ask_is_gone_after_restart_and_never_stored() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    rig.ask_at_start().unwrap();
    let id = rig.ask_for("start.echo");
    rig.monitor
        .approve_pending(&id, ApprovalChoice::Session)
        .unwrap();
    assert_eq!(rig.run_echo("a", "x")["ok"], true);
    let row = rig.grant_row("start.echo");
    assert_eq!(
        row.duration,
        crate::broker::GrantDuration::Session,
        "{row:?}"
    );
    match std::fs::read_to_string(rig.profile.path().join("grants.toml")) {
        Ok(stored) => assert!(!stored.contains("start.echo#"), "{stored}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("grants.toml could not be read: {error}"),
    }

    rig.service = CliOpService::default();
    rig.monitor = PermissionMonitor::reload_for_test(rig.profile.path());
    assert!(rig
        .submit("b", "start.echo", json!({"word": "x"}))
        .is_empty());
    rig.ask_for("start.echo");
    assert!(rig.poll().is_empty());
    assert_eq!(rig.launches().len(), 1, "the restart ran nothing unasked");
}

#[test]
fn a_call_made_while_its_start_ask_is_pending_waits_on_it_and_runs_after_allow() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    rig.ask_at_start().unwrap();
    let id = rig.ask_for("start.echo");
    assert!(rig
        .submit("r", "start.echo", json!({"word": "hi"}))
        .is_empty());
    assert_eq!(rig.pending().len(), 4, "the call filed no ask of its own");
    assert!(rig.poll().is_empty());
    rig.assert_not_launched();
    rig.monitor
        .approve_pending(&id, ApprovalChoice::Session)
        .unwrap();
    let reply = rig.replies(1).remove(0);
    assert_eq!(reply["request_id"], "r");
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["data"]["argv"], json!(["hi"]));
}

#[test]
fn a_call_parked_on_a_start_ask_times_out_or_cancels_and_leaves_the_start_ask_open() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    rig.approval_timeout = Duration::from_millis(50);
    rig.ask_at_start().unwrap();
    let id = rig.ask_for("start.echo");
    assert!(rig
        .submit("slow", "start.echo", json!({"word": "x"}))
        .is_empty());
    let parked = Instant::now();
    let reply = rig.replies(1).remove(0);
    assert!(parked.elapsed() >= Duration::from_millis(50));
    assert_eq!(code_of(&reply), "approval_timeout", "{reply}");
    assert!(
        rig.is_open(&id),
        "a timed-out call leaves the start ask open"
    );

    rig.approval_timeout = Duration::from_secs(60);
    assert!(rig
        .submit("gone", "start.echo", json!({"word": "x"}))
        .is_empty());
    assert_eq!(code_of(&rig.cancel("gone")[0]), "cancelled");
    assert!(
        rig.is_open(&id),
        "a cancelled call leaves the start ask open"
    );
    assert_eq!(rig.pending().len(), 4);
    rig.assert_not_launched();
}

#[test]
fn relaunch_retires_every_start_ask_and_parked_call() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    rig.ask_at_start().unwrap();
    let asks: Vec<String> = rig
        .pending()
        .into_iter()
        .map(|p| p.pending_request_id)
        .collect();
    assert_eq!(asks.len(), 4);
    assert!(rig
        .submit("r", "start.echo", json!({"word": "x"}))
        .is_empty());
    rig.retire();
    assert!(!rig.service.has_work());
    for ask in &asks {
        rig.assert_retired(ask);
        assert!(!is_start_ask(ask), "the host set forgets it");
    }
    assert!(rig.poll().is_empty());
    rig.assert_not_launched();
}

#[test]
fn a_special_file_in_the_plugin_folder_refuses_start_with_a_named_error() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    let fifo = rig.plugin_dir.join("pipe");
    let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    // A stall would block a test thread forever; watch it from here.
    let dir = rig.plugin_dir.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(crate::app::package::content_digest(&dir).map_err(|e| e.to_string()));
    });
    let digest = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("hashing the plugin folder stalled on a FIFO");
    let error = digest.expect_err("a FIFO is not package content");
    assert!(error.contains("pipe"), "{error}");
    let (code, message) = rig
        .ask_at_start()
        .expect_err("start refuses its operations");
    assert_eq!(code, "package_invalid");
    assert!(message.contains("not a regular file"), "{message}");
    assert!(rig.pending().is_empty());
    rig.assert_not_launched();
}

// ---- Stint 2044 review round ----

/// R1: the service's own teardown retires every ask it filed.
#[test]
fn dropping_the_service_retires_its_start_asks_and_parked_calls() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    rig.ask_at_start().unwrap();
    let asks: Vec<String> = rig
        .pending()
        .into_iter()
        .map(|p| p.pending_request_id)
        .collect();
    assert_eq!(asks.len(), 4);
    // A call-time ask of its own, beside the start asks: its start ask was
    // denied, so the call asks for itself.
    let denied = rig.ask_for("start.list");
    rig.monitor
        .approve_pending(&denied, ApprovalChoice::Deny)
        .unwrap();
    assert!(rig.submit("own", "start.list", json!({})).is_empty());
    let own = rig.ask_for("start.list");
    drop(std::mem::take(&mut rig.service));
    for ask in asks.iter().filter(|id| **id != denied) {
        rig.assert_retired(ask);
        assert!(!is_start_ask(ask));
    }
    rig.assert_retired(&own);
    assert!(rig.pending().is_empty());
    rig.assert_not_launched();
}

/// R6: an instance on the same pane id (an overlay over the instance that
/// filed them) is handed the same asks by the broker and owns none of them.
#[test]
fn an_instance_sharing_a_pane_id_cannot_retire_the_other_instances_asks() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    rig.ask_at_start().unwrap();
    let asks: Vec<String> = rig
        .pending()
        .into_iter()
        .map(|p| p.pending_request_id)
        .collect();
    let covered = std::mem::take(&mut rig.service);
    let shared = rig.ask_at_start().unwrap();
    assert_eq!((shared.asked, shared.waiting), (0, 4), "{shared:?}");
    // Its call on an operation without slots times out and is cancelled.
    rig.approval_timeout = Duration::from_millis(50);
    assert!(rig.submit("t", "start.list", json!({})).is_empty());
    assert_eq!(code_of(&rig.replies(1)[0]), "approval_timeout");
    rig.retire();
    drop(std::mem::take(&mut rig.service));
    for ask in &asks {
        assert!(
            rig.is_open(ask),
            "{ask} still belongs to the covered instance"
        );
        assert!(is_start_ask(ask));
    }
    rig.service = covered;
    rig.retire();
    for ask in &asks {
        rig.assert_retired(ask);
    }
}

/// R6 (a): another pane files and owns its own asks.
#[test]
fn another_pane_files_its_own_start_asks() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    rig.ask_at_start().unwrap();
    let first = std::mem::take(&mut rig.service);
    rig.who.pane_id = 5;
    let second = rig.ask_at_start().unwrap();
    assert_eq!(second.asked, 4, "{second:?}");
    assert_eq!(rig.pending().len(), 8);
    drop(first);
    assert_eq!(rig.pending().len(), 4, "the first pane's asks went with it");
    assert!(rig.pending().iter().all(|p| p.instance_id == Some(5)));
}

/// R7: a call is checked against its declaration and values before the
/// package is hashed, and a plugin that declares nothing hashes nothing.
#[test]
fn invalid_calls_and_empty_declarations_never_hash_the_package() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    // Hashing would refuse this folder, so a hash shows as package_invalid.
    let fifo = std::ffi::CString::new(rig.plugin_dir.join("pipe").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let unknown = rig.submit("u", "start.nope", json!({}));
    assert_eq!(code_of(&unknown[0]), "unknown_operation", "{}", unknown[0]);
    let bad = rig.submit("b", "start.echo", json!({"word": 7}));
    assert_eq!(code_of(&bad[0]), "invalid_argument", "{}", bad[0]);
    let start = MANIFEST.find("[plugin]").unwrap();
    std::fs::write(
        rig.plugin_dir.join("manifest.toml"),
        format!("schema_version = 2\n\n{}", &MANIFEST[start..]),
    )
    .unwrap();
    assert_eq!(rig.ask_at_start(), Ok(StartAsks::default()));
}

/// R8: a refused start logs the manifest's own text escaped and bounded.
#[test]
fn a_refused_start_logs_plugin_text_on_one_bounded_line() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    let junk = format!("{}\n\u{1b}[31m = \"", "x".repeat(5000));
    std::fs::write(rig.plugin_dir.join("manifest.toml"), &junk).unwrap();
    let logs = crate::testing::test_log::capture();
    assert!(rig.ask_at_start().is_err());
    let line = logs
        .lines()
        .into_iter()
        .find(|l| l.contains("refused its operations at start"))
        .expect("the refusal is logged");
    assert!(!line.contains('\n') && !line.contains('\u{1b}'), "{line:?}");
    assert!(line.chars().count() < 3 * crate::host::guest_text::MAX_LINE_CHARS);
}

/// Stint 2044 review 2: the manifest as it is now must still declare
/// `cli.operations`; the pane's launch snapshot alone is not enough.
#[test]
fn a_manifest_that_drops_cli_operations_refuses_calls_and_asks_nothing() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    std::fs::write(
        rig.plugin_dir.join("manifest.toml"),
        START_MANIFEST.replace(r#"capabilities = ["cli.operations"]"#, "capabilities = []"),
    )
    .unwrap();
    assert_eq!(rig.ask_at_start(), Ok(StartAsks::default()));
    assert!(rig.pending().is_empty());
    let reply = rig.submit("c", "start.list", json!({}));
    assert_eq!(code_of(&reply[0]), "capability_missing", "{}", reply[0]);
    rig.assert_not_launched();
}

/// Review 2, medium 4: an instance on the same pane id (an overlay) that
/// borrowed the covered instance's start asks parks a call with values on
/// that card instead of filing a second card beside it.
#[test]
fn an_overlay_call_with_values_parks_on_the_covered_instances_start_ask() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    rig.ask_at_start().unwrap();
    let echo = rig.ask_for("start.echo");
    let covered = std::mem::take(&mut rig.service);
    let shared = rig.ask_at_start().unwrap();
    assert_eq!((shared.asked, shared.waiting), (0, 4), "{shared:?}");
    assert!(rig
        .submit("v", "start.echo", json!({"word": "hi"}))
        .is_empty());
    assert_eq!(
        rig.pending().len(),
        4,
        "no second card: {:?}",
        rig.pending()
    );
    rig.monitor
        .approve_pending(&echo, ApprovalChoice::Session)
        .unwrap();
    let reply = rig.replies(1);
    assert_eq!(reply[0]["ok"], json!(true), "{}", reply[0]);
    // The borrowed ask stays the covered instance's.
    drop(std::mem::take(&mut rig.service));
    assert!(is_start_ask(&echo));
    drop(covered);
}

/// Review 2, medium 5: once a sibling pane's answer stands, a fresh call in
/// this pane runs on it rather than waiting on its own still-open start ask,
/// and that start ask is retired.
#[test]
fn a_call_runs_on_a_siblings_standing_grant_instead_of_parking() {
    let mut rig = Rig::with_manifest(START_MANIFEST);
    rig.ask_at_start().unwrap();
    let first = std::mem::take(&mut rig.service);
    let first_list = rig.ask_for("start.list");
    rig.who.pane_id = 5;
    rig.ask_at_start().unwrap();
    let own_list = rig
        .pending()
        .into_iter()
        .find(|p| {
            p.instance_id == Some(5)
                && p.resource_id
                    .as_deref()
                    .is_some_and(|r| r.starts_with("start.list#"))
        })
        .expect("pane 5's own start.list ask")
        .pending_request_id;
    rig.monitor
        .approve_pending(&first_list, ApprovalChoice::Session)
        .unwrap();
    assert!(rig.submit("x", "start.list", json!({})).is_empty());
    let reply = rig.replies(1);
    assert_eq!(reply[0]["ok"], json!(true), "{}", reply[0]);
    rig.assert_retired(&own_list);
    assert!(!is_start_ask(&own_list));
    drop(first);
}

/// Review 2, low 7: an answered call-time ask is no longer kept as owned,
/// whether it was denied or approved.
#[test]
fn answered_call_asks_leave_nothing_owned() {
    let mut rig = Rig::new();
    assert!(rig
        .submit("d", "fixture.echo", json!({"word": "no"}))
        .is_empty());
    assert_eq!(rig.service.owned_len_for_test(), 1);
    rig.decide(ApprovalChoice::Deny);
    assert_eq!(code_of(&rig.replies(1)[0]), "denied");
    assert_eq!(rig.service.owned_len_for_test(), 0, "after a denial");
    assert!(rig
        .submit("o", "fixture.echo", json!({"word": "yes"}))
        .is_empty());
    rig.decide(ApprovalChoice::Once);
    assert_eq!(rig.replies(1)[0]["ok"], json!(true));
    assert_eq!(rig.service.owned_len_for_test(), 0, "after an approval");
}
