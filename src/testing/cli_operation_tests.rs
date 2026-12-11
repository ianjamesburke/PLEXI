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
        let root = tempfile::tempdir().unwrap();
        let plugin_dir = root.path().join("app");
        let workspace = root.path().join("ws");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(plugin_dir.join("manifest.toml"), MANIFEST).unwrap();
        std::fs::write(plugin_dir.join("main.py"), MAIN_PY).unwrap();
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

    fn wait_for_approval(&mut self, pane: u64, hidden: bool) -> String {
        self.until(pane, hidden, "an approval request", |_, _| {
            !Self::pending().is_empty()
        });
        Self::pending()[0].pending_request_id.clone()
    }

    fn launches(&self) -> Vec<String> {
        fixture::launches(&self.workspace)
    }
}

/// Stint 1238 slice 4b. `cli.operations` only lets a plugin ask, so it is
/// implicit when declared: nothing is asked or stored for it, and every exact
/// operation still asks for itself. A denial of it stops the next submit in
/// the open pane.
#[test]
fn declaring_cli_operations_asks_nothing_and_each_operation_still_asks() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(
        r#"[{"id":"r1","op":"fixture.echo","values":{"word":"hi"}},
            {"id":"r2","op":"fixture.children"},
            {"id":"r3","op":"fixture.echo","values":{"word":"hi"}}]"#,
    );
    let first = e2e.wait_for_approval(pane, false);
    let first_resource = E2e::pending()[0].resource_id.clone();
    let open: Vec<_> = E2e::monitor()
        .host_records()
        .pending()
        .into_iter()
        .filter(|row| row.actor_id == "cliop-e2e")
        .map(|row| row.tool)
        .collect();
    assert_eq!(open, ["cli.op.read"], "one ask, for the operation");
    assert!(!E2e::monitor()
        .grant_store()
        .records()
        .iter()
        .any(|row| row.target_id == "cli.operations"));
    E2e::monitor()
        .approve_pending(&first, ApprovalChoice::Always)
        .unwrap();
    e2e.until(pane, false, "the second operation's own ask", |_, _| {
        E2e::pending()
            .first()
            .is_some_and(|row| row.pending_request_id != first && row.resource_id != first_resource)
    });
    let second = E2e::pending()[0].clone();
    assert!(
        second
            .resource_id
            .as_deref()
            .is_some_and(|id| id.starts_with("fixture.children#")),
        "{second:?}"
    );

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
        .approve_pending(&second.pending_request_id, ApprovalChoice::Deny)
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
    let text = E2e::pending()[0].ask.lines().join("\n").clone();
    assert!(text.contains("Plexi does not sandbox"), "{text}");
    E2e::monitor()
        .approve_pending(&id, ApprovalChoice::Once)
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
        .approve_pending(&id, ApprovalChoice::Once)
        .unwrap();
    e2e.until(pane, true, "the result in an inactive context", |_, t| {
        t.as_deref().is_some_and(|t| t.starts_with("cliop:ok:r1:"))
    });
    assert_eq!(e2e.launches().len(), 1);
}

#[test]
fn denial_reaches_the_plugin_and_launches_nothing() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(ECHO_PLAN);
    let id = e2e.wait_for_approval(pane, false);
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
    let id = e2e.wait_for_approval(pane, false);
    E2e::monitor()
        .approve_pending(&id, ApprovalChoice::Once)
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
fn a_physical_key_in_the_attention_overlay_approves_once_and_the_fixture_runs() {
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
    // Option 1 is "Allow once"; the digit travels the production key path.
    e2e.h.press_key(egui::Key::Num1, egui::Modifiers::NONE);
    e2e.until(pane, false, "the result", |_, t| {
        t.as_deref().is_some_and(|t| t.starts_with("cliop:ok:r1:"))
    });
    assert_eq!(e2e.launches().len(), 1);
    assert!(
        E2e::pending().is_empty(),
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

/// Stint 1951. The guest is the operation's caller: when it exits while its
/// operation waits, the ask closes as requester gone, a late approval fails
/// and nothing runs.
#[test]
fn a_guest_that_exits_retires_its_waiting_operation_ask() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(ECHO_PLAN);
    let ask = e2e.wait_for_approval(pane, false);
    e2e.h
        .app
        .windows
        .iter()
        .find_map(|w| w.panes.get(&pane))
        .and_then(Pane::as_view)
        .and_then(|p| match &p.runtime {
            ViewRuntime::Python(py) => Some(py),
            _ => None,
        })
        .expect("python pane")
        .stop_guest_for_test();
    e2e.until(pane, false, "the exited guest's ask to close", |_, _| {
        E2e::monitor().host_records().pending_id(&ask).is_none()
    });
    let monitor = E2e::monitor();
    assert_eq!(
        monitor
            .host_records()
            .question(&ask)
            .and_then(|r| r.resolution),
        Some(NeedsYouResolution::Retired)
    );
    assert!(
        monitor.approve_pending(&ask, ApprovalChoice::Once).is_err(),
        "a late click mints nothing"
    );
    e2e.h.run_frames(10);
    assert!(e2e.launches().is_empty(), "nothing ran");
}

/// `plexi pane state` for `pane` as an outside caller sees it.
fn pane_state(h: &mut HostHarness, pane: u64) -> serde_json::Value {
    let peer = crate::broker::caller::PeerWitness::capture(std::process::id());
    super::socket_policy_tests::send(
        h,
        serde_json::json!({"type": "get_pane_state", "pane_id": pane}),
        Some(peer),
    )
}

/// Stint 2032. A plugin pane whose operation is parked for approval reports
/// the waiting request in its pane state, the host draws it, and both clear on
/// the decision. The socket cannot approve it.
#[test]
fn a_parked_operation_shows_waiting_on_its_pane_until_decided() {
    let mut e2e = E2e::new(true);
    let pane = e2e.launch(
        r#"[{"id":"r1","op":"fixture.echo","values":{"word":"hi"}},
            {"id":"r2","op":"fixture.echo","values":{"word":"hi"}}]"#,
    );
    let first = e2e.wait_for_approval(pane, false);
    let state = pane_state(&mut e2e.h, pane);
    assert_eq!(state["waiting_on_you"]["id"], first, "{state}");
    // Stint 2038: the same typed scopes the overlay shows.
    let wait = &state["waiting_on_you"];
    assert_eq!(wait["scopes"][0]["verb"], "run", "{state}");
    assert!(
        wait["scopes"][0]["commands"][0]["argv"].is_array(),
        "{state}"
    );
    assert_eq!(wait["lifetimes"][0], "once", "{state}");

    let peer = crate::broker::caller::PeerWitness::capture(std::process::id());
    let refused = super::socket_policy_tests::send(
        &mut e2e.h,
        serde_json::json!({"type": "resolve_needs_you", "id": first, "approve": true}),
        Some(peer),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(
        E2e::monitor().host_records().pending_id(&first).is_some(),
        "the socket approved nothing"
    );
    assert_eq!(pane_state(&mut e2e.h, pane)["waiting_on_you"]["id"], first);

    E2e::monitor()
        .approve_pending(&first, ApprovalChoice::Once)
        .unwrap();
    e2e.until(pane, false, "the second ask", |_, _| {
        E2e::pending()
            .first()
            .is_some_and(|row| row.pending_request_id != first)
    });
    let second = E2e::pending()[0].pending_request_id.clone();
    let state = pane_state(&mut e2e.h, pane);
    assert_eq!(
        state["waiting_on_you"]["id"], second,
        "approve cleared the first: {state}"
    );

    E2e::monitor()
        .approve_pending(&second, ApprovalChoice::Deny)
        .unwrap();
    e2e.until(pane, false, "the denial", |_, t| {
        t.as_deref() == Some("cliop:fail:r2:denied")
    });
    let state = pane_state(&mut e2e.h, pane);
    assert!(
        state["waiting_on_you"].is_null(),
        "deny cleared it: {state}"
    );
}

/// Stint 2032: how many clicks a plugin declaring four read operations costs
/// on first use, each answered "Always allow" (recorded in AUTHORING.md).
#[test]
fn four_declared_read_operations_ask_once_each() {
    let mut e2e = E2e::new(true);
    let extra: String = ["fixture.two", "fixture.three", "fixture.four"]
        .iter()
        .map(|id| {
            format!(
                "[[cli_operation]]\nid = \"{id}\"\nexecutable = \"fixturecli\"\nargv = [\"echo\", \"{id}\"]\ntimeout_ms = 10000\n[cli_operation.output]\nformat = \"json\"\nmax_bytes = 4096\n[cli_operation.authority]\nmode = \"read\"\n\n"
            )
        })
        .collect();
    std::fs::write(
        e2e.plugin_dir.join("manifest.toml"),
        format!("{MANIFEST}\n{extra}"),
    )
    .unwrap();
    let pane = e2e.launch(
        r#"[{"id":"r1","op":"fixture.echo","values":{"word":"hi"}},
            {"id":"r2","op":"fixture.two"},
            {"id":"r3","op":"fixture.three"},
            {"id":"r4","op":"fixture.four"},
            {"id":"r5","op":"fixture.echo","values":{"word":"hi"}}]"#,
    );
    let mut clicks = Vec::new();
    while clicks.len() < 4 {
        e2e.until(pane, false, "the next ask", |_, _| {
            E2e::pending()
                .first()
                .is_some_and(|row| !clicks.contains(&row.pending_request_id))
        });
        let id = E2e::pending()[0].pending_request_id.clone();
        E2e::monitor()
            .approve_pending(&id, ApprovalChoice::Always)
            .unwrap();
        clicks.push(id);
    }
    e2e.until(pane, false, "the fifth request runs unasked", |_, t| {
        t.as_deref().is_some_and(|t| t.starts_with("cliop:ok:r5:"))
    });
    assert_eq!(clicks.len(), 4);
    assert!(E2e::pending().is_empty());
}
