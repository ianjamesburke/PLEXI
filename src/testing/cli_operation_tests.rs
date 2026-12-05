//! End-to-end proof of approved CLI operations: a real sandboxed Python plugin
//! requests an operation, a person decides, and a real compiled fixture CLI runs
//! (or provably does not). Hidden-window and inactive-context servicing included.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::broker::gate::{ApprovalChoice, NeedsYouResolution, PermissionMonitor};
use crate::host::cli_ops::fixture;
use crate::host::pane::{Pane, ViewRuntime};
use crate::release::ReleaseFeature;

use super::HostHarness;

const MAIN_PY: &str = r#"import json
from plexi_sdk.effects import CliOperation, SetTitle
from plexi_sdk.events import CliOperationResult
from plexi_sdk.ui import Column, Text

PLAN = []


def _title(event):
    if event.ok:
        return "cliop:ok:" + event.request_id + ":" + json.dumps(event.data, sort_keys=True)
    return "cliop:fail:" + event.request_id + ":" + str(event.error_code)


def _send(step):
    return CliOperation(
        request_id=step["id"], operation_id=step["op"], values=step.get("values", {})
    )


def init(size, args):
    global PLAN
    PLAN = json.loads(args[0]) if args else []
    out = [SetTitle("cliop:start")]
    if PLAN:
        out.append(_send(PLAN.pop(0)))
    return out


def update(event):
    if isinstance(event, CliOperationResult):
        out = [SetTitle(_title(event))]
        if PLAN:
            out.append(_send(PLAN.pop(0)))
        return out
    return []


def view():
    return Column([Text("cli operation fixture")])
"#;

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
id = "fixture.children"
executable = "fixturecli"
argv = ["spawn-child"]
timeout_ms = 60000
[cli_operation.output]
format = "json"
max_bytes = 4096
[cli_operation.authority]
mode = "read"

[plugin]
id = "cliop-e2e"
name = "Cli Op E2E"
version = "0.1.0"
description = "approved operation end-to-end fixture"

[plugin.capabilities]
capabilities = ["cli.operations"]

[runtime]
kind = "python"
entry = "main.py"

[[contributes.views]]
id = "cliop-e2e.main"
default = true
"#;

struct E2e {
    root: tempfile::TempDir,
    plugin_dir: PathBuf,
    workspace: PathBuf,
    _search: crate::host::cli_ops::TestSearchDirsGuard,
    _experiments: Option<crate::release::TestExperimentsGuard>,
    h: HostHarness,
}

impl E2e {
    fn new(enabled: bool) -> Self {
        Self::with(MANIFEST, MAIN_PY, enabled)
    }

    fn with(manifest: &str, main_py: &str, enabled: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let plugin_dir = root.path().join("app");
        let workspace = root.path().join("ws");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        std::fs::write(plugin_dir.join("main.py"), main_py).unwrap();
        let bin = fixture::install("a", &root.path().join("bin/fixturecli"));
        let search =
            crate::host::cli_ops::set_test_search_dirs(vec![bin.parent().unwrap().to_path_buf()]);
        let experiments =
            enabled.then(|| crate::release::set_test_experiments(&[ReleaseFeature::CliOperations]));
        Self {
            h: HostHarness::new(),
            root,
            plugin_dir,
            workspace,
            _search: search,
            _experiments: experiments,
        }
    }

    fn launch(&mut self, plan: &str) -> u64 {
        let dir = self.plugin_dir.clone();
        self.launch_from(&dir, plan)
    }

    /// A second plugin with the same operations under another id.
    fn other_plugin(&self, id: &str) -> PathBuf {
        let dir = self.root.path().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.toml"),
            MANIFEST
                .replace("id = \"cliop-e2e\"", &format!("id = \"{id}\""))
                .replace("cliop-e2e.main", &format!("{id}.main")),
        )
        .unwrap();
        std::fs::write(dir.join("main.py"), MAIN_PY).unwrap();
        dir
    }

    fn launch_from(&mut self, plugin_dir: &std::path::Path, plan: &str) -> u64 {
        let before = self.h.state().open_panes;
        self.h
            .app
            .trust_plugin_path_for_test(&plugin_dir.to_string_lossy());
        self.h
            .app
            .launch_view_by_path_with_layout(
                &plugin_dir.to_string_lossy(),
                None,
                Some(self.workspace.clone()),
                &[plan.to_string()],
            )
            .expect("launch fixture plugin");
        self.h
            .state()
            .open_panes
            .into_iter()
            .find(|id| !before.contains(id))
            .expect("a pane appears")
    }

    fn title(&self, pane: u64) -> Option<String> {
        self.h
            .app
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane))
            .and_then(Pane::as_view)
            .and_then(|p| match &p.runtime {
                ViewRuntime::Python(py) => Some(py.display_name()),
                _ => None,
            })
    }

    fn monitor() -> std::sync::Arc<PermissionMonitor> {
        PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap()
    }

    fn pending() -> Vec<crate::broker::gate::PendingView> {
        Self::monitor()
            .host_records()
            .pending()
            .into_iter()
            .filter(|p| p.tool.starts_with("cli.op."))
            .collect()
    }

    /// Frames until `done` holds. `hidden` runs logic-only passes.
    fn until(
        &mut self,
        pane: u64,
        hidden: bool,
        what: &str,
        done: impl Fn(&E2e, Option<String>) -> bool,
    ) {
        let start = Instant::now();
        loop {
            if hidden {
                self.h.run_hidden_frames(1);
            } else {
                self.h.run_frames(1);
            }
            let title = self.title(pane);
            if done(self, title.clone()) {
                return;
            }
            assert!(
                start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(30)),
                "timed out waiting for {what} (title: {title:?})"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The open ask for `operation` (stint 2044: filed when the plugin
    /// starts, so a call waits on it).
    fn ask_for(operation: &str) -> Option<String> {
        let prefix = format!("{operation}#");
        Self::pending()
            .into_iter()
            .find(|p| {
                p.resource_id
                    .as_deref()
                    .is_some_and(|r| r.starts_with(&prefix))
            })
            .map(|p| p.pending_request_id)
    }

    fn wait_for_ask(&mut self, pane: u64, hidden: bool, operation: &str) -> String {
        self.until(pane, hidden, operation, |_, _| {
            Self::ask_for(operation).is_some()
        });
        Self::ask_for(operation).unwrap()
    }

    fn wait_for_approval(&mut self, pane: u64, hidden: bool) -> String {
        self.wait_for_ask(pane, hidden, "fixture.echo")
    }

    fn launches(&self) -> Vec<String> {
        fixture::launches(&self.workspace)
    }
}

/// Stint 1238 slice 4b. `cli.operations` only lets a plugin ask, so it is
/// implicit when declared: nothing is asked or stored for it, and every exact
/// operation still asks for itself (stint 2044: each one when the plugin
/// starts). A denial of it stops the next submit in the open pane.
#[test]
fn declaring_cli_operations_asks_nothing_and_each_operation_still_asks() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(
        r#"[{"id":"r1","op":"fixture.echo","values":{"word":"hi"}},
            {"id":"r2","op":"fixture.children"},
            {"id":"r3","op":"fixture.echo","values":{"word":"hi"}}]"#,
    );
    let first = e2e.wait_for_approval(pane, false);
    let second = e2e.wait_for_ask(pane, false, "fixture.children");
    let mut open: Vec<_> = E2e::monitor()
        .host_records()
        .pending()
        .into_iter()
        .filter(|row| row.actor_id == "cliop-e2e")
        .map(|row| row.tool)
        .collect();
    open.sort();
    assert_eq!(
        open,
        ["cli.op.read", "cli.op.read"],
        "one ask per operation"
    );
    assert!(!E2e::monitor()
        .grant_store()
        .records()
        .iter()
        .any(|row| row.target_id == "cli.operations"));
    E2e::monitor()
        .approve_pending(&first, ApprovalChoice::Always)
        .unwrap();
    e2e.until(pane, false, "r1 ran", |e2e, _| e2e.launches().len() == 1);

    E2e::monitor().seed_grants_for_test(
        [crate::broker::GrantRecord::plugin_capability(
            "cliop-e2e",
            &e2e.workspace,
            crate::app::permissions::Capability::CliOperations,
            crate::broker::Decision::Deny,
        )],
        crate::broker::gate::TestGrantSeed::Seal,
    );
    E2e::monitor()
        .approve_pending(&second, ApprovalChoice::Deny)
        .unwrap();
    // r3 is the exact operation "Always allow" covers; only stage 1 stops it.
    e2e.until(pane, false, "the third submit refused", |_, title| {
        title.as_deref() == Some("cliop:fail:r3:capability_missing")
    });
    assert_eq!(e2e.launches().len(), 1, "only r1 ran");
}

const ECHO_PLAN: &str = r#"[{"id":"r1","op":"fixture.echo","values":{"word":"hi"}}]"#;

#[test]
fn sandboxed_plugin_gets_a_correlated_result_after_approval_while_the_window_is_hidden() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(ECHO_PLAN);
    let id = e2e.wait_for_approval(pane, false);
    assert!(
        e2e.launches().is_empty(),
        "nothing runs before the decision"
    );
    let text = E2e::pending()[0].input_summary.clone();
    assert!(text.contains("full authority"), "{text}");
    E2e::monitor()
        .approve_pending(&id, ApprovalChoice::Session)
        .unwrap();
    // From here no `App::ui` pass runs at all.
    e2e.until(pane, true, "the result", |_, t| {
        t.as_deref().is_some_and(|t| t.starts_with("cliop:ok:r1:"))
    });
    let title = e2e.title(pane).unwrap();
    assert!(title.contains(r#""argv": ["hi"]"#), "{title}");
    assert_eq!(e2e.launches().len(), 1);
}

#[test]
fn result_arrives_while_the_apps_context_is_inactive_and_the_window_hidden() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(ECHO_PLAN);
    let id = e2e.wait_for_approval(pane, false);
    // Move the person to another context: the plugin's window is now inactive.
    let other = tempfile::tempdir().unwrap();
    let ctx_id = crate::testing::reserve_test_context_id();
    let idx = super::harness_tests::push_secondary_context(&mut e2e.h, ctx_id, other.path());
    e2e.h.app.active_window = idx;
    assert!(
        e2e.h.app.windows[0].panes.contains_key(&pane),
        "the pane stays in its own window"
    );
    E2e::monitor()
        .approve_pending(&id, ApprovalChoice::Session)
        .unwrap();
    e2e.until(pane, true, "the result in an inactive context", |_, t| {
        t.as_deref().is_some_and(|t| t.starts_with("cliop:ok:r1:"))
    });
    assert_eq!(e2e.launches().len(), 1);
}

#[test]
fn denial_reaches_the_plugin_and_launches_nothing() {
    let mut e2e = E2e::new(true);
    let logs = crate::testing::test_log::capture();
    let pane = e2e.launch(ECHO_PLAN);
    let id = e2e.wait_for_approval(pane, false);
    // A Deny refuses the calls waiting on it; a later call asks again.
    e2e.until(pane, false, "r1 waiting on its start ask", |_, _| {
        logs.lines()
            .iter()
            .any(|l| l.contains("waits on its start ask"))
    });
    E2e::monitor()
        .approve_pending(&id, ApprovalChoice::Deny)
        .unwrap();
    e2e.until(pane, true, "the denial", |_, t| {
        t.as_deref() == Some("cliop:fail:r1:denied")
    });
    assert!(e2e.launches().is_empty());
}

#[test]
fn experiment_off_refuses_before_any_approval_or_launch() {
    let mut e2e = E2e::new(false);
    let pane = e2e.launch(ECHO_PLAN);
    e2e.until(pane, false, "the gate error", |_, t| {
        t.as_deref() == Some("cliop:fail:r1:disabled")
    });
    assert!(
        E2e::pending().is_empty(),
        "a disabled experiment asks nobody"
    );
    assert!(e2e.launches().is_empty());
}

#[test]
fn closing_the_plugin_kills_a_running_operation_and_its_children() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(r#"[{"id":"k","op":"fixture.children","values":{}}]"#);
    let id = e2e.wait_for_ask(pane, false, "fixture.children");
    E2e::monitor()
        .approve_pending(&id, ApprovalChoice::Session)
        .unwrap();
    let pid_file = e2e.workspace.join(".child-pid");
    e2e.until(pane, true, "the program to start", |_, _| pid_file.exists());
    let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "child runs before close");
    e2e.h.app.close_pane_by_id(pane);
    e2e.h.run_frames(2);
    let start = Instant::now();
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(5)),
            "grandchild {pid} survived closing the plugin"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_physical_key_in_the_attention_overlay_allows_until_quit_and_the_fixture_runs() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(ECHO_PLAN);
    let id = e2e.wait_for_approval(pane, false);
    assert!(e2e.launches().is_empty());
    e2e.h.app.sync_attention_queue();
    assert!(
        e2e.h.app.open_decision_overlay_for_ask(&id),
        "the operation approval is in the attention queue"
    );
    e2e.h.app.arm_decision_overlay_for_test();
    // Option 1 of a start ask is "Allow until Plexi quits"; the digit
    // travels the production key path.
    e2e.h.press_key(egui::Key::Num1, egui::Modifiers::NONE);
    e2e.until(pane, false, "the result", |_, t| {
        t.as_deref().is_some_and(|t| t.starts_with("cliop:ok:r1:"))
    });
    assert_eq!(e2e.launches().len(), 1);
    assert_eq!(
        E2e::monitor().approval_resolution(&id),
        Some(ApprovalChoice::Session)
    );
    assert!(
        E2e::monitor().host_records().pending_id(&id).is_none(),
        "the decision closed the approval request"
    );
}

#[test]
fn revocation_of_a_remembered_operation_survives_a_restart() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(ECHO_PLAN);
    let id = e2e.wait_for_approval(pane, false);
    E2e::monitor()
        .approve_pending(&id, ApprovalChoice::Always)
        .unwrap();
    e2e.until(pane, true, "the result", |_, t| {
        t.as_deref().is_some_and(|t| t.starts_with("cliop:ok:r1:"))
    });
    let grant = E2e::monitor()
        .host_records()
        .entries()
        .into_iter()
        .find(|row| row.tool == "cli.op.read" && row.kind == "allow")
        .expect("the remembered grant is in the Permissions inventory");
    assert!(E2e::monitor()
        .revoke_grant_id(&grant.id)
        .expect("revoke saved"));
    // Restart: the process cache is dropped and the sealed store reloaded.
    let monitor = PermissionMonitor::reload_for_test(&crate::config::config_dir());
    assert!(
        monitor
            .host_records()
            .entries()
            .iter()
            .all(|row| !(row.tool == "cli.op.read" && row.kind == "allow")),
        "a revoked grant must not come back after restart"
    );
    let pane = e2e.launch(r#"[{"id":"r2","op":"fixture.echo","values":{"word":"again"}}]"#);
    e2e.wait_for_approval(pane, false);
    assert_eq!(
        e2e.launches().len(),
        1,
        "revoked consent launched nothing new"
    );
}

/// Stint 1622. Relaunching a plugin's runtime (hot reload) retires the CLI
/// operation asks its old guest made: the ask is gone, approving it fails and
/// nothing runs. Asks from another pane and another plugin stay open.
#[test]
fn relaunch_retires_the_old_guests_cli_operation_asks() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(ECHO_PLAN);
    let old = e2e.wait_for_approval(pane, false);
    let sibling = e2e.launch(ECHO_PLAN);
    let other_dir = e2e.other_plugin("cliop-e2e-other");
    let other = e2e.launch_from(&other_dir, ECHO_PLAN);
    let ask_of = |pane: u64| {
        E2e::pending()
            .into_iter()
            .find(|p| p.instance_id == Some(pane))
            .map(|p| p.pending_request_id)
    };
    e2e.until(
        pane,
        false,
        "asks from the sibling and the other plugin",
        |_, _| ask_of(sibling).is_some() && ask_of(other).is_some(),
    );
    let sibling_ask = ask_of(sibling).unwrap();
    let other_ask = ask_of(other).unwrap();

    assert!(e2e.h.app.reload_view_pane(pane, "test"), "relaunch");

    let monitor = E2e::monitor();
    assert!(
        monitor.host_records().pending_id(&old).is_none(),
        "the old ask is gone"
    );
    assert_eq!(
        monitor
            .host_records()
            .question(&old)
            .and_then(|r| r.resolution),
        Some(NeedsYouResolution::Retired)
    );
    assert!(
        monitor.approve_pending(&old, ApprovalChoice::Once).is_err(),
        "a retired ask cannot be approved"
    );
    // The new guest asks again under a new id; the old approval ran nothing.
    e2e.until(pane, false, "the new guest's own ask", |_, _| {
        ask_of(pane).is_some_and(|id| id != old)
    });
    e2e.h.run_frames(10);
    assert!(
        e2e.launches().is_empty(),
        "the old guest's request never ran"
    );
    for (who, id) in [("sibling pane", &sibling_ask), ("other plugin", &other_ask)] {
        assert!(
            monitor.host_records().pending_id(id).is_some(),
            "{who}'s ask is untouched"
        );
        assert_eq!(
            monitor
                .host_records()
                .question(id)
                .and_then(|r| r.resolution),
            None,
            "{who}'s ask is still open"
        );
    }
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
id = "cliop-start"
name = "Cli Op Start"
version = "0.1.0"
description = "operations asked for at start"

[plugin.capabilities]
capabilities = ["cli.operations", "timer"]

[runtime]
kind = "python"
entry = "main.py"

[[contributes.views]]
id = "cliop-start.main"
default = true
"#;

/// `args[0]` picks the start: "idle" makes no call; "call" and "exit" make
/// one echo call, and after a moment "exit" ends the guest. "exit-at-init"
/// makes no call and ends the guest as soon as it starts.
const START_PY: &str = r#"import os
from plexi_sdk.effects import CliOperation, SetTimer, SetTitle
from plexi_sdk.events import TimerFired
from plexi_sdk.ui import Column, Text

END = ""


def init(size, args):
    global END
    END = args[0] if args else "idle"
    if END == "exit-at-init":
        os._exit(0)
    out = [SetTitle("cliop:start")]
    if END in ("call", "exit"):
        out.append(CliOperation(request_id="r1", operation_id="start.echo", values={"word": "hi"}))
    if END == "exit":
        out.append(SetTimer(id=1, delay_ms=1500))
    return out


def update(event):
    if isinstance(event, TimerFired) and END == "exit":
        os._exit(0)
    return []


def view():
    return Column([Text("start ask fixture")])
"#;

fn start_asks(pane: u64) -> Vec<String> {
    E2e::pending()
        .into_iter()
        .filter(|p| p.actor_id == "cliop-start" && p.instance_id == Some(pane))
        .map(|p| p.pending_request_id)
        .collect()
}

#[test]
fn a_plugin_with_four_operations_has_four_asks_pending_right_after_it_starts() {
    let mut e2e = E2e::with(START_MANIFEST, START_PY, true);
    let logs = crate::testing::test_log::capture();
    let pane = e2e.launch("idle");
    // The first pass that services the pane files them, before the guest
    // has said anything.
    e2e.h.run_frames(1);
    assert_eq!(start_asks(pane).len(), 4, "asked in the first pass");
    e2e.h.run_frames(5);
    let pending: Vec<_> = E2e::pending()
        .into_iter()
        .filter(|p| p.actor_id == "cliop-start")
        .collect();
    assert_eq!(pending.len(), 4, "asked once, not every pass: {pending:?}");
    assert_eq!(
        pending.iter().filter(|p| p.tool == "cli.op.mutate").count(),
        1
    );
    assert!(e2e.launches().is_empty());
    assert!(
        logs.lines().iter().any(|l| l.contains(
            "cli_ops: plugin=cliop-start asked 4 operation(s) at start, 0 already allowed"
        )),
        "{:?}",
        logs.lines()
    );
}

#[test]
fn a_start_ask_offers_no_allow_once_and_the_keyboard_allows_until_quit() {
    let mut e2e = E2e::with(START_MANIFEST, START_PY, true);
    let pane = e2e.launch("idle");
    e2e.until(pane, false, "four asks at start", |_, _| {
        start_asks(pane).len() == 4
    });
    e2e.h.app.sync_attention_queue();
    let asks = start_asks(pane);
    let bars: Vec<_> = e2e
        .h
        .app
        .attention_queue
        .items
        .iter()
        .filter(|bar| asks.contains(&bar.id))
        .collect();
    assert_eq!(bars.len(), 4, "every start ask is in the queue");
    for bar in bars {
        let keys: Vec<&str> = bar.options.iter().map(|o| o.key.as_str()).collect();
        assert_eq!(keys, ["allow_session", "allow_always", "deny"], "{bar:?}");
        assert_eq!(bar.options[0].label, "Allow until Plexi quits");
        assert!(bar.options[0].recommended, "Enter picks the narrowest");
        assert!(
            bar.options.iter().all(|o| !o.label.contains("once")),
            "{bar:?}"
        );
    }

    let logs = crate::testing::test_log::capture();
    e2e.h.app.focus_approval();
    let focused = e2e
        .h
        .app
        .arm_approval_keyboard_for_test()
        .expect("the keyboard is on an ask");
    assert!(asks.contains(&focused));
    // The card offers plain Deny only: no permanent deny from the keyboard.
    e2e.h.press_key(egui::Key::A, egui::Modifiers::SHIFT);
    // Let A go, so the next A is a fresh press rather than a repeat.
    e2e.h.frame(egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        }],
        ..Default::default()
    });
    e2e.h.app.arm_approval_keyboard_for_test();
    e2e.h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(E2e::monitor().approval_resolution(&focused), None);
    assert!(E2e::monitor().host_records().pending_id(&focused).is_some());
    // A grants nothing while the card is not shown: it opens the card.
    assert!(e2e.h.app.attention_queue.decision_overlay.is_none());
    e2e.h.app.focus_approval();
    let focused = e2e.h.app.arm_approval_keyboard_for_test().unwrap();
    e2e.h.press_key(egui::Key::A, egui::Modifiers::NONE);
    assert_eq!(E2e::monitor().approval_resolution(&focused), None);
    assert_eq!(
        e2e.h
            .app
            .attention_queue
            .decision_overlay
            .as_ref()
            .map(|overlay| overlay.ask_id.clone()),
        Some(focused.clone()),
        "A opened the start ask's card: {:?}",
        logs.lines()
    );
    // The card's first choice, picked on the card, allows until Plexi quits.
    e2e.h.run_frames(2);
    e2e.h.app.arm_decision_overlay_for_test();
    e2e.h.press_key(egui::Key::Num1, egui::Modifiers::NONE);
    assert_eq!(
        E2e::monitor().approval_resolution(&focused),
        Some(ApprovalChoice::Session)
    );
}

#[derive(Clone, Copy, Debug)]
enum End {
    Exit,
    Fail,
    Close,
    Relaunch,
}

/// The plugin ends with its start asks open and a call parked on one: none
/// is left to answer, and an Allow afterwards runs no program.
fn an_end_leaves_no_start_ask(end: End) {
    let mut e2e = E2e::with(START_MANIFEST, START_PY, true);
    let logs = crate::testing::test_log::capture();
    let pane = e2e.launch(match end {
        End::Exit => "exit",
        End::Fail | End::Close | End::Relaunch => "call",
    });
    e2e.until(pane, false, "four asks and a parked call", |_, _| {
        start_asks(pane).len() == 4
            && logs
                .lines()
                .iter()
                .any(|l| l.contains("waits on its start ask"))
    });
    let asks = start_asks(pane);
    match end {
        End::Fail => {
            // What a fatal error report or a dead runtime does to the pane.
            let view = e2e
                .h
                .app
                .windows
                .iter_mut()
                .find_map(|w| w.panes.get_mut(&pane))
                .and_then(Pane::as_view_mut)
                .expect("python pane");
            match &mut view.runtime {
                ViewRuntime::Python(py) => py.fail_for_test("start ask fixture fails"),
                _ => panic!("pane {pane} is not a Python pane"),
            }
        }
        End::Exit => e2e.until(pane, false, "the guest's end", |_, _| {
            asks.iter()
                .all(|id| E2e::monitor().host_records().pending_id(id).is_none())
        }),
        End::Close => {
            e2e.h.app.close_pane_by_id(pane);
            e2e.h.run_frames(2);
        }
        End::Relaunch => assert!(e2e.h.app.reload_view_pane(pane, "test"), "relaunch"),
    }
    let reason = match end {
        End::Exit => Some("retired 4 start ask(s): guest exited"),
        End::Fail => Some("retired 4 start ask(s): guest failed"),
        End::Relaunch => Some("retired 4 start ask(s): runtime relaunched"),
        // The host retires a closed pane's asks; the service goes with it.
        End::Close => None,
    };
    if let Some(reason) = reason {
        assert!(
            logs.lines().iter().any(|l| l.contains(reason)),
            "{end:?}: {:?}",
            logs.lines()
        );
    }
    let monitor = E2e::monitor();
    for id in &asks {
        assert!(
            monitor.host_records().pending_id(id).is_none(),
            "{end:?}: {id} is gone"
        );
        assert_eq!(
            monitor
                .host_records()
                .question(id)
                .and_then(|r| r.resolution),
            Some(NeedsYouResolution::Retired),
            "{end:?}"
        );
        assert!(
            monitor
                .approve_pending(id, ApprovalChoice::Session)
                .is_err(),
            "{end:?}: a retired ask cannot be allowed"
        );
        assert!(!crate::host::cli_ops::service::is_start_ask(id));
    }
    e2e.h.run_frames(10);
    assert!(e2e.launches().is_empty(), "{end:?}: nothing ran");
    match end {
        End::Relaunch => {
            e2e.until(pane, false, "the new guest's own asks", |_, _| {
                start_asks(pane).len() == 4
            });
            assert!(start_asks(pane).iter().all(|id| !asks.contains(id)));
        }
        End::Exit | End::Fail | End::Close => assert!(
            E2e::pending().iter().all(|p| p.actor_id != "cliop-start"),
            "{end:?}: no ask is left"
        ),
    }
}

#[test]
fn a_guest_that_exits_leaves_no_start_ask_or_parked_call() {
    an_end_leaves_no_start_ask(End::Exit);
}

#[test]
fn a_guest_that_fails_leaves_no_start_ask_or_parked_call() {
    an_end_leaves_no_start_ask(End::Fail);
}

#[test]
fn closing_the_pane_leaves_no_start_ask_or_parked_call() {
    an_end_leaves_no_start_ask(End::Close);
}

#[test]
fn relaunch_retires_the_old_guests_start_asks_and_parked_call() {
    an_end_leaves_no_start_ask(End::Relaunch);
}

/// Visual review: a start ask in the decision overlay, in a dark and a light
/// theme. Writes `plexi-2044-start-ask-<theme>.png` to the temp directory.
#[test]
fn a_start_ask_renders_in_the_decision_overlay_for_visual_review() {
    for theme in ["plexi-dusk", "plexi-dawn"] {
        let mut e2e = E2e::with(START_MANIFEST, START_PY, true);
        let pane = e2e.launch("idle");
        e2e.until(pane, false, "four asks at start", |_, _| {
            start_asks(pane).len() == 4
        });
        let app = &mut e2e.h.app;
        let cfg = crate::ui::theme::preset_colors(theme).unwrap();
        app.colors = crate::ui::theme::Colors::from_config(&cfg);
        app.theme = crate::ui::theme::terminal_theme(
            &cfg,
            crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
        );
        crate::ui::theme::setup_style(&app.ctx, &app.colors);
        app.sync_attention_queue();
        let id = E2e::ask_for("start.set").unwrap();
        assert!(app.open_decision_overlay_for_ask(&id));
        e2e.h.run_frames(3);
        let path = std::env::temp_dir().join(format!("plexi-2044-start-ask-{theme}.png"));
        e2e.h.render_png(&path).expect("render the start ask");
        eprintln!("SCREENSHOT {}", path.display());
    }
}

// ---- Stint 2044 review round ----

impl E2e {
    /// Open `plugin_dir` over the focused pane, in its slot.
    fn launch_overlay(&mut self, plugin_dir: &std::path::Path, plan: &str) -> u64 {
        self.h
            .app
            .trust_plugin_path_for_test(&plugin_dir.to_string_lossy());
        self.h
            .app
            .launch_view_by_path_with_layout(
                &plugin_dir.to_string_lossy(),
                Some("overlay".to_string()),
                Some(self.workspace.clone()),
                &[plan.to_string()],
            )
            .expect("launch the overlay")
            .expect("the overlay has a pane")
    }

    fn manifest_id(&self, pane: u64) -> Option<String> {
        self.h
            .app
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane))
            .and_then(Pane::as_view)
            .map(|view| view.manifest_id.clone())
    }

    fn python(&mut self, pane: u64) -> &mut crate::host::wasm_python::LivePythonPane {
        let view = self
            .h
            .app
            .windows
            .iter_mut()
            .find_map(|w| w.panes.get_mut(&pane))
            .and_then(Pane::as_view_mut)
            .expect("python pane");
        match &mut view.runtime {
            ViewRuntime::Python(py) => py,
            _ => panic!("pane {pane} is not a Python pane"),
        }
    }
}

fn plugin_asks(actor: &str) -> Vec<String> {
    E2e::pending()
        .into_iter()
        .filter(|p| p.actor_id == actor)
        .map(|p| p.pending_request_id)
        .collect()
}

fn assert_retired_and_unanswerable(ids: &[String]) {
    let monitor = E2e::monitor();
    for id in ids {
        assert!(
            monitor.host_records().pending_id(id).is_none(),
            "{id} is gone"
        );
        assert_eq!(
            monitor
                .host_records()
                .question(id)
                .and_then(|r| r.resolution),
            Some(NeedsYouResolution::Retired),
            "{id}"
        );
        assert!(monitor.approve_pending(id, ApprovalChoice::Always).is_err());
    }
}

/// R1: closing a focused Python overlay retires the asks it filed at start;
/// none becomes an ordinary card, and a later instance gets nothing from them.
#[test]
fn closing_a_focused_overlay_retires_its_start_asks() {
    let mut e2e = E2e::new(true);
    let covered = e2e.launch("[]");
    e2e.until(covered, false, "the covered plugin's asks", |_, _| {
        plugin_asks("cliop-e2e").len() == 2
    });
    let start_dir = e2e.other_plugin("unused");
    std::fs::write(start_dir.join("manifest.toml"), START_MANIFEST).unwrap();
    std::fs::write(start_dir.join("main.py"), START_PY).unwrap();
    let overlay = e2e.launch_overlay(&start_dir, "idle");
    assert_eq!(overlay, covered, "the overlay takes the focused slot");
    e2e.until(overlay, false, "the overlay's asks", |_, _| {
        plugin_asks("cliop-start").len() == 4
    });
    let asks = plugin_asks("cliop-start");
    let covered_asks = plugin_asks("cliop-e2e");

    e2e.h.app.close_focused();
    e2e.h.run_frames(2);
    assert_eq!(
        e2e.manifest_id(covered).as_deref(),
        Some("cliop-e2e"),
        "restored"
    );
    assert_retired_and_unanswerable(&asks);
    e2e.h.app.sync_attention_queue();
    assert!(
        e2e.h
            .app
            .attention_queue
            .items
            .iter()
            .all(|bar| !asks.contains(&bar.id)),
        "no retired ask is an ordinary card"
    );
    for id in &covered_asks {
        assert!(
            E2e::monitor().host_records().pending_id(id).is_some(),
            "the covered plugin keeps its own asks"
        );
    }
    let later = e2e.launch_from(&start_dir, "idle");
    e2e.until(later, false, "a later instance's own asks", |_, _| {
        start_asks(later).len() == 4
    });
    assert!(start_asks(later).iter().all(|id| !asks.contains(id)));
    assert!(e2e.launches().is_empty());
}

/// R2: a guest that exits while an overlay covers it leaves no ask, and
/// nothing has to uncover it first.
#[test]
fn a_guest_that_exits_while_covered_leaves_no_start_ask() {
    let mut e2e = E2e::with(START_MANIFEST, START_PY, true);
    let logs = crate::testing::test_log::capture();
    let pane = e2e.launch("exit-at-init");
    // Asks are filed in the pass that sends init, so the guest ends after
    // its asks are open and is covered before any pass sees it end.
    e2e.until(pane, false, "four asks at start", |_, _| {
        start_asks(pane).len() == 4
    });
    let asks = start_asks(pane);
    let cover = e2e.other_plugin("cliop-cover");
    assert_eq!(e2e.launch_overlay(&cover, "[]"), pane);
    e2e.until(pane, false, "the covered guest's asks retired", |_, _| {
        asks.iter()
            .all(|id| E2e::monitor().host_records().pending_id(id).is_none())
    });
    assert_eq!(
        e2e.manifest_id(pane).as_deref(),
        Some("cliop-cover"),
        "still covered"
    );
    assert_retired_and_unanswerable(&asks);
    assert!(
        logs.lines()
            .iter()
            .any(|l| l.contains("retired 4 start ask(s): guest exited")),
        "{:?}",
        logs.lines()
    );
}

/// Stint 2044: a reload to a manifest that names a different host never
/// leaves the pane with an empty host list, which means any host.
#[test]
fn a_reload_to_another_allowed_host_never_empties_the_host_list() {
    let caps = r#"capabilities = ["cli.operations", "timer"]"#;
    let manifest = |host: &str| {
        START_MANIFEST.replace(
            caps,
            &format!(
                "capabilities = [\"cli.operations\", \"timer\", \"net.http\"]\nallowed_hosts = [\"{host}\"]"
            ),
        )
    };
    let mut e2e = E2e::with(&manifest("a.example"), START_PY, true);
    let pane = e2e.launch("idle");
    e2e.h.run_frames(2);
    assert_eq!(e2e.python(pane).allowed_hosts_for_test(), ["a.example"]);
    std::fs::write(e2e.plugin_dir.join("manifest.toml"), manifest("b.example")).unwrap();
    assert!(e2e.h.app.reload_view_pane(pane, "test"), "relaunch");
    assert!(
        !e2e.python(pane).allowed_hosts_for_test().is_empty(),
        "an empty list allows every host"
    );
}

/// R3: a guest marked failed files no start asks and submits no call, even
/// while its thread runs on and its messages are still drained.
#[test]
fn a_failed_guest_files_no_start_asks_and_submits_no_call() {
    let mut e2e = E2e::with(START_MANIFEST, START_PY, true);
    let logs = crate::testing::test_log::capture();
    // Failed before its first pass: nothing is ever asked at start.
    let early = e2e.launch("idle");
    e2e.python(early)
        .fail_for_test("failed before its first pass");
    for _ in 0..10 {
        e2e.python(early).poll_runtime_state();
    }
    assert!(start_asks(early).is_empty(), "{:?}", E2e::pending());
    // Failed once init is out: the guest's call still arrives and is drained,
    // but it is never submitted.
    let late = e2e.launch("call");
    e2e.until(late, false, "init sent", |_, _| {
        logs.lines()
            .iter()
            .any(|l| l.contains("plugin::cliop-start: sending Python init"))
    });
    e2e.python(late).fail_for_test("failed after init");
    let start = Instant::now();
    while e2e.title(late).as_deref() != Some("cliop:start") {
        e2e.python(late).poll_runtime_state();
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(30)),
            "the guest's init effects never arrived"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    for _ in 0..10 {
        e2e.python(late).poll_runtime_state();
    }
    assert!(
        plugin_asks("cliop-start").is_empty(),
        "{:?}",
        E2e::pending()
    );
    assert!(
        logs.lines()
            .iter()
            .all(|l| !l.contains("cli_ops: submit plugin=cliop-start")),
        "{:?}",
        logs.lines()
    );
}

/// R4: a relaunch reads the capabilities the plugin declares now. A plugin
/// that dropped `cli.operations` files no start asks after its reload.
#[test]
fn a_relaunch_after_dropping_cli_operations_files_no_start_asks() {
    let mut e2e = E2e::with(START_MANIFEST, START_PY, true);
    let pane = e2e.launch("idle");
    e2e.until(pane, false, "four asks at start", |_, _| {
        start_asks(pane).len() == 4
    });
    let asks = start_asks(pane);
    std::fs::write(
        e2e.plugin_dir.join("manifest.toml"),
        START_MANIFEST.replace(
            r#"capabilities = ["cli.operations", "timer"]"#,
            r#"capabilities = ["timer"]"#,
        ),
    )
    .unwrap();
    assert!(e2e.h.app.reload_view_pane(pane, "test"), "relaunch");
    assert_retired_and_unanswerable(&asks);
    e2e.h.run_frames(10);
    assert!(start_asks(pane).is_empty(), "{:?}", E2e::pending());
}
