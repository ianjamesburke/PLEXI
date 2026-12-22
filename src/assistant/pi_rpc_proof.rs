use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Pi {
    child: Child,
    input: ChildStdin,
    output: Receiver<Value>,
}

impl Pi {
    fn start(root: &Path, extension: &Path, session: Option<&Path>) -> Self {
        let mut command = Command::new("pi");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
            .env("HOME", root)
            .env("PI_OFFLINE", "1")
            .current_dir(root)
            .args(["--mode", "rpc", "--agent-dir"])
            .arg(root.join("agent"))
            .args(["--no-extensions", "-e"])
            .arg(extension)
            .args([
                "--provider",
                "rpc-proof",
                "--model",
                "fixture",
                "--no-builtin-tools",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(session) = session {
            command.arg("--session").arg(session);
        }
        let mut child = command.spawn().expect("start installed Pi 1.7");
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.expect("read Pi RPC stdout");
                let record = serde_json::from_str(&line).expect("Pi stdout is JSONL");
                if sender.send(record).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            output,
        }
    }

    fn send(&mut self, record: Value) {
        eprintln!("pi-rpc stdin {record}");
        writeln!(self.input, "{record}").expect("send Pi RPC command");
    }

    fn wait_for(&self, description: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
        loop {
            let record = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("waiting for Pi {description}: {error}"));
            eprintln!("pi-rpc {record}");
            if matches(&record) {
                return record;
            }
        }
    }

    fn response(&self, id: &str) -> Value {
        let record = self.wait_for(id, |line| line["type"] == "response" && line["id"] == id);
        assert_eq!(record["success"], true, "{record}");
        record["data"].clone()
    }

    fn delta(&self, text: &str) {
        self.wait_for("text_delta", |line| {
            line["type"] == "message_update"
                && line["assistantMessageEvent"]["type"] == "text_delta"
                && line["assistantMessageEvent"]["delta"] == text
        });
    }
}

impl Drop for Pi {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires installed Pi 1.7 on PATH; uses an isolated offline fixture model"]
fn installed_pi_rpc_prompt_stream_abort_resume() {
    let root = tempfile::tempdir().unwrap();
    let extension = root.path().join("proof.ts");
    std::fs::write(
        &extension,
        include_str!("../../tests/fixtures/pi-rpc-provider.ts"),
    )
    .unwrap();
    let mut pi = Pi::start(root.path(), &extension, None);

    pi.send(json!({"id":"prompt","type":"prompt","message":"Remember this first turn"}));
    assert_eq!(pi.response("prompt")["disposition"], "started");
    pi.delta("Pi RPC fixture reply.");
    let completed = pi.wait_for("settled", |line| line["type"] == "agent_settled");
    assert_eq!(completed["aborted"], false);
    pi.send(json!({"id":"state","type":"get_state"}));
    let state = pi.response("state");
    let session = Path::new(state["sessionFile"].as_str().unwrap());
    assert!(session.starts_with(root.path()) && session.is_file());

    pi.send(json!({"id":"interrupted","type":"prompt","message":"wait for abort"}));
    assert_eq!(pi.response("interrupted")["disposition"], "started");
    pi.delta("Waiting for abort.");
    pi.send(json!({"id":"abort","type":"abort"}));
    let mut aborted = false;
    let mut acknowledged = false;
    while !aborted || !acknowledged {
        let line = pi.wait_for("abort completion", |line| {
            line["id"] == "abort" || line["type"] == "agent_settled"
        });
        if line["id"] == "abort" {
            assert_eq!(line["success"], true, "{line}");
            acknowledged = true;
        } else {
            assert_eq!(line["aborted"], true, "{line}");
            aborted = true;
        }
    }
    drop(pi);

    let mut resumed = Pi::start(root.path(), &extension, Some(session));
    resumed.send(json!({"id":"resumed-state","type":"get_state"}));
    let resumed_state = resumed.response("resumed-state");
    assert_eq!(resumed_state["sessionId"], state["sessionId"]);
    assert_eq!(resumed_state["sessionFile"], state["sessionFile"]);
    resumed.send(json!({"id":"history","type":"get_messages"}));
    let messages = resumed.response("history");
    let history = messages["messages"].to_string();
    assert!(history.contains("Remember this first turn"), "{history}");
    assert!(history.contains("Pi RPC fixture reply."), "{history}");

    resumed.send(json!({"id":"confirm","type":"prompt","message":"show confirm"}));
    assert_eq!(resumed.response("confirm")["disposition"], "started");
    let confirm = resumed.wait_for("confirm dialog", |line| {
        line["type"] == "extension_ui_request" && line["method"] == "confirm"
    });
    assert_eq!(confirm["title"], "Run the fixture tool?");
    resumed.send(json!({"type":"extension_ui_response","id":confirm["id"],"confirmed":false}));
    let blocked = resumed.wait_for("refused fixture tool", |line| {
        line["type"] == "tool_execution_end"
    });
    assert_eq!(blocked["isError"], true);
    resumed.wait_for("settled", |line| line["type"] == "agent_settled");

    resumed.send(json!({"id":"select","type":"prompt","message":"show select"}));
    assert_eq!(resumed.response("select")["disposition"], "started");
    let select = resumed.wait_for("select dialog", |line| {
        line["type"] == "extension_ui_request" && line["method"] == "select"
    });
    assert_eq!(select["options"], json!(["Blue", "Green"]));
    resumed.send(json!({"type":"extension_ui_response","id":select["id"],"value":"Green"}));
    let selected = resumed.wait_for("selection result", |line| {
        line["type"] == "tool_execution_end"
    });
    assert_eq!(selected["result"]["content"][0]["text"], "Green");
    resumed.wait_for("settled", |line| line["type"] == "agent_settled");
}

#[test]
fn assistant_open_preserves_the_terminal_authority_and_uses_a_distinct_pane() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut harness = crate::testing::HostHarness::new();
    let terminal = harness.add_focused_terminal();
    let authority = harness
        .app
        .pane_authority(terminal)
        .expect("terminal grant");
    harness.app.open_assistant_pane();

    let context_id = harness.app.windows[0].context_id;
    let (assistant, _) = harness
        .app
        .find_view_pane_by_type("assistant", Some(context_id))
        .expect("opened the Assistant");
    assert_ne!(assistant, terminal);
    let lookup = harness
        .app
        .pane_authority(terminal)
        .expect("terminal grant after Assistant opens");
    assert!(std::sync::Arc::ptr_eq(&authority, &lookup));
    assert!(harness.app.terminal_incarnation(assistant).is_none());
}

#[test]
fn assistant_window_close_revokes_proxy_credential_and_stops_pi_before_disposal() {
    assert_assistant_removal_stops_pi(false);
}

#[test]
fn assistant_context_delete_revokes_proxy_credential_and_stops_pi_before_disposal() {
    assert_assistant_removal_stops_pi(true);
}

#[test]
fn assistant_pi_cross_context_socket_consent() {
    use crate::broker::caller::PeerWitness;
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::broker::pane_authority::GrantSource;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, pane, root, pid| {
        let peer = PeerWitness::for_live_pids(&[pid]);
        let own_context = harness.app.router.active().context_id;
        let foreign_root = root.parent().unwrap().join("other-workspace");
        std::fs::create_dir(&foreign_root).unwrap();
        harness.app.new_context_at_path(foreign_root, GrantSource::DesktopInput);
        let foreign_context = harness.app.router.active().context_id;
        assert_ne!(own_context, foreign_context);
        let foreign = harness.add_test_pane();
        let inspect = |harness: &mut crate::testing::HostHarness, target| {
            send(harness, json!({"type":"get_pane_state", "pane_id":target}), Some(peer.clone()))
        };
        assert_eq!(inspect(harness, pane)["pane_id"], pane);
        let refused = inspect(harness, foreign);
        assert_eq!(refused["error_code"], "approval_required", "{refused}");
        let monitor = PermissionMonitor::for_profile(harness.profile_dir()).unwrap();
        let pending = monitor.host_records().pending();
        assert_eq!(pending.len(), 1, "{pending:?}");
        // The ask names the target's context by name, as alpha's did.
        let target = harness
            .app
            .windows
            .iter()
            .find(|window| window.panes.contains_key(&foreign))
            .unwrap()
            .context_id;
        let name = harness.app.context_name_for(target);
        assert!(!name.is_empty());
        let text = pending[0].ask.lines().join("\n");
        assert!(text.contains(&format!("In context {name} (#{target}).")), "{text}");
        let request = &pending[0].pending_request_id;
        assert_eq!(inspect(harness, foreign)["error_code"], "approval_required");
        assert_eq!(monitor.host_records().pending().len(), 1);
        assert!(monitor.host_records().open().iter().any(|item| &item.id == request));

        // This fixture exercises the same decision function as a desktop click.
        monitor.approve_pending(request, ApprovalChoice::Session).unwrap();
        assert_eq!(inspect(harness, foreign)["pane_id"], foreign);
        let audit = monitor.host_records().audit();
        assert!(audit.iter().any(|row| row.kind == "ask"));
        let allowed = audit.iter().find(|row| row.kind == "grant").unwrap();
        assert!(monitor.revoke_grant_id(&allowed.grant_id).unwrap());
        assert_eq!(inspect(harness, foreign)["error_code"], "approval_required");
        assert!(monitor.host_records().audit().iter().any(|row| {
            row.kind == "revoke" && row.grant_id == allowed.grant_id
        }));
    });
}

#[test]
fn assistant_pi_fix_permission_list_only_reports_local_panes() {
    use crate::broker::caller::PeerWitness;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, pane, _, pid| {
        harness.run_frames(2);
        let request = json!({"type":"list_permission_requests"});
        let outside = PeerWitness::for_live_pids(&[std::process::id()]);
        let all = send(harness, request.clone(), Some(outside));
        let ids = |reply: &serde_json::Value| -> Vec<u64> {
            let rows = reply["panes"].as_array().unwrap();
            rows.iter().map(|row| row["id"].as_u64().unwrap()).collect()
        };
        let window = harness
            .app
            .windows
            .iter()
            .find(|window| window.panes.contains_key(&pane))
            .unwrap();
        let context_id = window.context_id;
        let local: Vec<u64> = harness
            .app
            .windows
            .iter()
            .filter(|window| window.context_id == context_id)
            .flat_map(|window| window.panes.keys().copied())
            .collect();
        assert!(
            ids(&all).iter().any(|id| !local.contains(id)),
            "needs a foreign pane to filter: {all}"
        );

        let reply = send(harness, request, Some(PeerWitness::for_live_pids(&[pid])));
        assert!(ids(&reply).contains(&pane), "{reply}");
        assert!(ids(&reply).iter().all(|id| local.contains(id)), "{reply}");
    });
}

#[test]
fn assistant_pi_click_refuses_builtin_and_requires_cross_context_grant_for_canvas() {
    use crate::broker::caller::PeerWitness;
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::broker::pane_authority::GrantSource;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, pane, root, pid| {
        let peer = PeerWitness::for_live_pids(&[pid]);
        let click = |harness: &mut crate::testing::HostHarness, pane_id, x| {
            send(
                harness,
                json!({"type":"click_pane", "pane_id":pane_id, "x":x, "y":15.0}),
                Some(peer.clone()),
            )
        };
        harness.run_frames(2);
        let outside = click(harness, pane, -100.0);
        assert_eq!(outside["error_code"], "permission_denied", "{outside}");
        assert!(!harness.app.pending_pane_inputs.contains_key(&pane));

        let inside = click(harness, pane, 15.0);
        assert_eq!(inside["error_code"], "permission_denied", "{inside}");
        assert_eq!(
            inside["error"],
            "The Assistant cannot click in builtin panes."
        );
        assert!(!harness.app.pending_pane_inputs.contains_key(&pane));

        let foreign_root = root.parent().unwrap().join("click-workspace");
        std::fs::create_dir(&foreign_root).unwrap();
        harness
            .app
            .new_context_at_path(foreign_root, GrantSource::DesktopInput);
        let foreign = harness.launch_dev_view("canvas-click-probe");
        harness.run_frames(2);
        let refused = click(harness, foreign, 15.0);
        assert_eq!(refused["error_code"], "approval_required", "{refused}");

        let monitor = PermissionMonitor::for_profile(harness.profile_dir()).unwrap();
        let pending = monitor.host_records().pending();
        assert_eq!(pending.len(), 1);
        monitor
            .approve_pending(&pending[0].pending_request_id, ApprovalChoice::Once)
            .unwrap();
        let allowed = click(harness, foreign, 15.0);
        assert_eq!(allowed["ok"], true, "{allowed}");
        assert_eq!(
            click(harness, foreign, 15.0)["error_code"],
            "approval_required"
        );
    });
}

#[test]
fn assistant_pi_drag_checks_both_builtin_endpoints_and_refuses_window_pointer_input() {
    use crate::broker::caller::PeerWitness;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, pane, _, pid| {
        let foreign = harness.add_test_pane();
        let peer = PeerWitness::for_live_pids(&[pid]);
        let drag = |harness: &mut crate::testing::HostHarness, pane_id, from_x, to_x| {
            send(
                harness,
                json!({"type":"drag_pane", "pane_id":pane_id,
                    "from":[from_x,15.0], "to":[to_x,30.0]}),
                Some(peer.clone()),
            )
        };
        let refused = drag(harness, foreign, -100.0, 30.0);
        assert_eq!(refused["error_code"], "approval_required", "{refused}");

        harness.run_frames(2);
        for (from, to) in [(-100.0, 30.0), (15.0, -100.0)] {
            let outside = drag(harness, pane, from, to);
            assert!(
                harness.app.pending_pane_pointer_frames.is_empty(),
                "{outside}"
            );
            assert_eq!(outside["error_code"], "permission_denied", "{outside}");
            assert_eq!(
                outside["error"],
                "Drag endpoints must be inside the visible target pane."
            );
        }
        let inside = drag(harness, pane, 15.0, 30.0);
        assert!(
            harness.app.pending_pane_pointer_frames.is_empty(),
            "{inside}"
        );
        assert_eq!(inside["error_code"], "permission_denied", "{inside}");
        assert_eq!(
            inside["error"],
            "The Assistant cannot drag in builtin panes."
        );
    });
}

#[test]
fn assistant_pi_drag_requires_a_revocable_cross_context_grant_for_canvas() {
    use crate::broker::caller::PeerWitness;
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::broker::pane_authority::GrantSource;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, _, root, pid| {
        let foreign_root = root.parent().unwrap().join("drag-workspace");
        std::fs::create_dir(&foreign_root).unwrap();
        harness
            .app
            .new_context_at_path(foreign_root, GrantSource::DesktopInput);
        let foreign_context = harness.app.router.active().context_id;
        let foreign = harness.launch_dev_view("canvas-click-probe");
        let peer = PeerWitness::for_live_pids(&[pid]);
        let drag = |harness: &mut crate::testing::HostHarness| {
            send(
                harness,
                json!({"type":"drag_pane", "pane_id":foreign,
                    "from":[15.0,15.0], "to":[30.0,30.0]}),
                Some(peer.clone()),
            )
        };
        for _ in 0..2 {
            let refused = drag(harness);
            assert_eq!(refused["error_code"], "approval_required", "{refused}");
            assert!(!harness.app.pending_pane_drags.contains_key(&foreign));
        }
        let monitor = PermissionMonitor::for_profile(harness.profile_dir()).unwrap();
        let pending = monitor.host_records().pending();
        assert_eq!(pending.len(), 1, "{pending:?}");
        monitor
            .approve_pending(&pending[0].pending_request_id, ApprovalChoice::Session)
            .unwrap();
        let allowed = drag(harness);
        assert_eq!(allowed["ok"], true, "{allowed}");
        assert!(harness.app.pending_pane_drags.remove(&foreign).is_some());
        assert!(harness.app.pending_pane_pointer_frames.is_empty());

        let audit = monitor.host_records().audit();
        let resource = format!("context:{foreign_context}/pane:{foreign}");
        let grant = audit
            .iter()
            .find(|row| row.kind == "grant" && row.resource_id == resource)
            .unwrap();
        assert!(monitor.revoke_grant_id(&grant.grant_id).unwrap());
        let revoked = drag(harness);
        assert_eq!(revoked["error_code"], "approval_required", "{revoked}");
        assert!(!harness.app.pending_pane_drags.contains_key(&foreign));
        assert!(monitor.host_records().audit().iter().any(|row| {
            row.kind == "revoke" && row.grant_id == grant.grant_id
        }));
    });
}

#[test]
fn assistant_pi_fix_one_grant_reads_terminal_state_and_capture() {
    use crate::broker::caller::PeerWitness;
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, _, _, pid| {
        let target = *harness.app.windows[0]
            .panes
            .iter()
            .find(|(_, pane)| pane.as_terminal().is_some())
            .unwrap()
            .0;
        let peer = PeerWitness::for_live_pids(&[pid]);
        let inspect = |harness: &mut crate::testing::HostHarness| {
            send(
                harness,
                json!({"type":"get_pane_state", "pane_id":target, "capture_lines":5}),
                Some(peer.clone()),
            )
        };
        assert_eq!(inspect(harness)["error_code"], "approval_required");
        let monitor = PermissionMonitor::for_profile(harness.profile_dir()).unwrap();
        let pending = monitor.host_records().pending();
        assert_eq!(pending.len(), 1);
        monitor
            .approve_pending(&pending[0].pending_request_id, ApprovalChoice::Once)
            .unwrap();
        let reply = inspect(harness);
        assert_eq!(reply["pane_id"], target);
        assert!(reply["capture"]["lines"].is_array(), "{reply}");
        assert!(monitor.host_records().pending().is_empty());
        assert_eq!(inspect(harness)["error_code"], "approval_required");
    });
}

#[test]
fn assistant_pi_fix_local_run_secrets_reaches_secret_broker() {
    use crate::broker::caller::PeerWitness;
    use crate::broker::pane_authority::GrantSource;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, _, root, pid| {
        let root = root.canonicalize().unwrap();
        let peer = PeerWitness::for_live_pids(&[pid]);
        let run = |harness: &mut crate::testing::HostHarness, cwd: &Path| {
            let workspace = crate::cli::resolve_commands_workspace_root(cwd);
            send(
                harness,
                json!({"type":"run_secrets", "cwd":cwd,
                "workspace_root":workspace, "command":"missing-2108-test-command"}),
                Some(peer.clone()),
            )
        };
        // A missing command exercises broker discovery and exits before any store access.
        let subdirectory = root.join("app");
        std::fs::create_dir(&subdirectory).unwrap();
        assert_eq!(
            crate::cli::resolve_commands_workspace_root(&subdirectory).as_deref(),
            Some(root.as_path())
        );
        for cwd in [&root, &subdirectory] {
            let reply = run(harness, cwd);
            assert_eq!(reply["status"], "error", "{reply}");
            assert!(
                reply["error"]
                    .as_str()
                    .unwrap()
                    .contains("has no secret-bearing definition"),
                "{reply}"
            );
        }

        let foreign = root.parent().unwrap().join("secret-workspace");
        std::fs::create_dir(&foreign).unwrap();
        harness
            .app
            .new_context_at_path(foreign.clone(), GrantSource::DesktopInput);
        let refused = run(harness, &foreign);
        assert_eq!(refused["error_code"], "approval_required", "{refused}");
    });
}

#[test]
fn assistant_pi_launches_in_its_context_root() {
    with_assistant_pi_fixture(|_, _, root, _| {
        let deadline =
            Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        loop {
            if let Ok(cwd) = std::fs::read_to_string(root.join("pi-cwd")) {
                if !cwd.is_empty() {
                    assert_eq!(Path::new(cwd.trim()), root.canonicalize().unwrap());
                    break;
                }
            }
            assert!(Instant::now() < deadline, "Pi did not start in {}", root.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    });
}

fn review_pi_approval(harness: &mut crate::testing::HostHarness, pane: u64) {
    let pi = harness.assistant_mut(pane).pi.as_mut().unwrap();
    let dialog = pi.dialogs.front_mut().unwrap();
    assert!(dialog.is_approval() && !dialog.review_open);
    dialog.review_open = true;
    harness.run_frames(2);
}

/// Stint 2185: after opening review, Enter allows a Pi approval and X
/// denies it; Esc and synthetic key frames answer nothing.
#[test]
fn assistant_pi_approval_answers_by_key_and_never_by_synthetic_input() {
    use super::pi_events::Event;
    with_assistant_pi_fixture(|harness, pane, root, _| {
        choose_ask(harness);
        let answers = || -> Vec<Value> {
            let deadline = Instant::now() + Duration::from_millis(200);
            loop {
                let sent: Vec<Value> = std::fs::read_to_string(root.join("pi-stdin"))
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|line| line["type"] == "extension_ui_response")
                    .collect();
                if Instant::now() >= deadline {
                    return sent;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let ask = |harness: &mut crate::testing::HostHarness, id: &str| {
            harness
                .assistant_mut(pane)
                .apply_pi_event(Event::ApprovalNeeded {
                    id: id.into(),
                    title: "Allow bash?".into(),
                    message: "pane send 3 hello".into(),
                });
            assert!(harness.app.pane_navigate(pane));
            harness.run_frames(2);
        };
        let pending = |harness: &mut crate::testing::HostHarness| {
            harness
                .assistant_mut(pane)
                .pi
                .as_ref()
                .unwrap()
                .dialogs
                .len()
        };

        ask(harness, "ask-allow");
        review_pi_approval(harness, pane);
        for key in [egui::Key::Enter, egui::Key::X] {
            // A pane key batch, as `plexi pane key` queues it: one tap.
            let edge = |pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            };
            assert!(harness.app.pane_navigate(pane));
            harness
                .app
                .pending_pane_inputs
                .entry(pane)
                .or_default()
                .push(egui::RawInput {
                    events: vec![edge(true), edge(false)],
                    ..Default::default()
                });
            harness.run_frames(1);
            assert!(
                harness.app.synthetic_input_frame,
                "{key:?} frame not synthetic"
            );
        }
        harness.press_key(egui::Key::Escape, egui::Modifiers::NONE);
        assert_eq!(
            pending(harness),
            1,
            "synthetic keys or Esc answered the ask"
        );
        assert!(answers().is_empty(), "sent {:?}", answers());
        review_pi_approval(harness, pane);

        let logs = crate::testing::test_log::capture();
        harness.press_key(egui::Key::Enter, egui::Modifiers::NONE);
        let trace = format!("ui: modal pi-prompt-{pane}-ask-allow key Enter chose allow_once");
        assert!(logs.lines().contains(&trace), "missing {trace:?}");
        assert_eq!(
            answers(),
            [json!({"type":"extension_ui_response","id":"ask-allow","confirmed":true})]
        );

        ask(harness, "ask-deny");
        review_pi_approval(harness, pane);
        harness.press_key(egui::Key::X, egui::Modifiers::NONE);
        assert_eq!(pending(harness), 0);
        assert_eq!(
            answers()[1],
            json!({"type":"extension_ui_response","id":"ask-deny","confirmed":false})
        );
    });
}

/// A context that already chose Ask: the first-open trust offer (stint 2120)
/// would otherwise sit in front of the approval.
fn choose_ask(harness: &mut crate::testing::HostHarness) {
    let context = harness.app.router.active().context_id;
    harness
        .app
        .assistant_tool_modes
        .insert(context, crate::config::AssistantToolMode::Ask);
}

/// Stint 2186: a bare `plexi` in Pi's bash reached the stable launcher, which
/// ran an old build against this host's socket; that client closed before
/// the host read its peer, so the call was refused as unidentified. Pi's
/// children now carry a pane's channel routing, and a send from one is
/// brokered as the Assistant's pane.
#[test]
fn the_assistants_pi_bash_sends_to_a_pane_as_the_assistant() {
    use crate::broker::caller::PeerWitness;
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::testing::socket_policy_tests::{open_request, read_client, send};

    let _channel = crate::config::set_test_channel("alpha");
    with_assistant_pi_fixture(|harness, pane, root, pi| {
        let deadline =
            Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        let (env, bash) = loop {
            let env = std::fs::read_to_string(root.join("pi-bash-env")).unwrap_or_default();
            let pid = std::fs::read_to_string(root.join("pi-bash-pid")).unwrap_or_default();
            if let (true, Ok(pid)) = (!env.is_empty(), pid.trim().parse::<u32>()) {
                break (env, pid);
            }
            assert!(Instant::now() < deadline, "Pi's child did not start");
            std::thread::sleep(Duration::from_millis(10));
        };
        // The stable launcher routes a bare `plexi` to this channel only
        // inside a Plexi pane (`plexi_distribution::transaction::launch`).
        let lines: Vec<&str> = env.lines().collect();
        assert!(lines.contains(&"PLEXI_RUNNING=1"), "{env}");
        assert!(lines.contains(&"PLEXI_CHANNEL=alpha"), "{env}");

        let target = harness.add_focused_terminal();
        harness.terminal_backend(target).enable_input_tap();
        let request = json!({"type":"send_to_pane","pane_id":target,"text":"echo hi","submit":false});
        let unrelated = send(harness, request.clone(), None);
        assert_eq!(unrelated["error_code"], "permission_denied", "{unrelated}");

        let mut line = request;
        line["response_file"] = json!(crate::rpc::response_file_in(
            harness.profile_dir(),
            "assistant-bash-send",
            "json"
        ));
        let line = line.to_string();
        let peer = PeerWitness::for_live_pids(&[bash, pi]);
        let client = open_request(harness, &line, Some(&peer));
        harness.hidden_frame();
        let monitor = PermissionMonitor::for_profile(harness.profile_dir()).unwrap();
        let approval = harness.app.pending_send_approvals[0].pending_request_id.clone();
        let ask = monitor.host_records().pending_id(&approval).unwrap();
        assert_eq!(ask.actor_id, format!("pane:{pane}"), "{ask:?}");
        monitor.approve_pending(&approval, ApprovalChoice::Once).unwrap();
        harness.hidden_frame();
        let reply = read_client(client, &line);
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(harness.terminal_backend(target).take_input_tap(), b"echo hi");
    });
}

fn terminals_in(harness: &crate::testing::HostHarness, context: u64) -> usize {
    harness
        .app
        .windows
        .iter()
        .filter(|window| window.context_id == context)
        .flat_map(|window| window.panes.values())
        .filter(|pane| pane.as_terminal().is_some())
        .count()
}

/// Stint 2240: `plexi pane new` from the Assistant's Pi opens a bare terminal
/// in the Assistant's own context without a host ask.
#[test]
fn the_assistants_pi_opens_a_bare_terminal_in_its_own_context() {
    use crate::broker::caller::PeerWitness;
    use crate::broker::gate::PermissionMonitor;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, _pane, _root, pid| {
        let peer = PeerWitness::for_live_pids(&[pid]);
        let context = harness.app.router.active().context_id;
        let before = terminals_in(harness, context);
        let reply = send(
            harness,
            json!({"type":"spawn_pane","type_id":"terminal","layout":"split_h"}),
            Some(peer),
        );
        assert!(reply.get("error").is_none() && reply.get("error_code").is_none(), "{reply}");
        assert_eq!(terminals_in(harness, context), before + 1, "{reply}");
        let monitor = PermissionMonitor::for_profile(harness.profile_dir()).unwrap();
        assert!(monitor.host_records().pending().is_empty());
    });
}

/// Stint 2240: a spawn that would run a command, launch an app or pick its
/// own destination is not a bare terminal, and stays behind the wall.
#[test]
fn the_assistants_pi_spawn_refuses_commands_apps_and_retargeting() {
    use crate::broker::caller::PeerWitness;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, _pane, root, pid| {
        let peer = PeerWitness::for_live_pids(&[pid]);
        let context = harness.app.router.active().context_id;
        let panes = |h: &crate::testing::HostHarness| {
            h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>()
        };
        let before = panes(harness);
        for (field, value) in [
            ("type_id", json!("file_browser")),
            ("args", json!(["echo", "hi"])),
            ("agent", json!("claude")),
            ("worktree", json!("some-branch")),
            ("path", json!(root.join("app"))),
            ("workspace_root", json!(root)),
            ("target_context", json!(context)),
            ("context_name", json!("other")),
            ("result_schema", json!({"type": "object"})),
        ] {
            let mut request = json!({"type":"spawn_pane","type_id":"terminal"});
            request[field] = value;
            let reply = send(harness, request, Some(peer.clone()));
            assert_eq!(reply["error_code"], "permission_denied", "{field}: {reply}");
            assert_eq!(panes(harness), before, "{field} opened a pane");
        }
    });
}

/// Stint 2240: an unanchored split lands in the active window, so with
/// another context in front the spawn is a cross-context request and asks.
#[test]
fn the_assistants_pi_spawn_into_another_context_asks_first() {
    use crate::broker::caller::PeerWitness;
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::broker::pane_authority::GrantSource;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, pane, root, pid| {
        let peer = PeerWitness::for_live_pids(&[pid]);
        let own = harness.app.router.active().context_id;
        let foreign_root = root.parent().unwrap().join("other-workspace");
        std::fs::create_dir(&foreign_root).unwrap();
        harness.app.new_context_at_path(foreign_root, GrantSource::DesktopInput);
        let foreign = harness.app.router.active().context_id;
        assert_ne!(own, foreign);
        let before = terminals_in(harness, foreign);
        // `plexi pane new` in Pi's bash anchors on the Assistant's own pane
        // (`PLEXI_PANE_ID`): that split stays home whatever window is active.
        let own_before = terminals_in(harness, own) + 1;
        let anchored = |harness: &mut crate::testing::HostHarness, from: u64| {
            send(
                harness,
                json!({"type":"spawn_pane","type_id":"terminal","args":[],"from_pane_id":from}),
                Some(peer.clone()),
            )
        };
        let home = anchored(harness, pane);
        assert!(home.get("error").is_none() && home.get("error_code").is_none(), "{home}");
        assert_eq!(terminals_in(harness, own), own_before, "{home}");
        assert_eq!(terminals_in(harness, foreign), before);
        let missing = anchored(harness, u64::MAX);
        assert_eq!(missing["error_code"], "permission_denied", "{missing}");
        assert!(harness.app.switch_to_context_restoring_last_pane(foreign));
        assert_eq!(harness.app.router.active().context_id, foreign);
        let spawn = |harness: &mut crate::testing::HostHarness| {
            send(
                harness,
                json!({"type":"spawn_pane","type_id":"terminal","layout":"split_h"}),
                Some(peer.clone()),
            )
        };
        let refused = spawn(harness);
        assert_eq!(refused["error_code"], "approval_required", "{refused}");
        assert_eq!(terminals_in(harness, foreign), before);
        let monitor = PermissionMonitor::for_profile(harness.profile_dir()).unwrap();
        let pending = monitor.host_records().pending();
        assert_eq!(pending.len(), 1, "{pending:?}");
        let name = harness.app.context_name_for(foreign);
        let text = pending[0].ask.lines().join("\n");
        assert!(text.contains(&format!("In context {name} (#{foreign}).")), "{text}");

        monitor
            .approve_pending(&pending[0].pending_request_id, ApprovalChoice::Session)
            .unwrap();
        let reply = spawn(harness);
        assert!(reply.get("error").is_none() && reply.get("error_code").is_none(), "{reply}");
        assert_eq!(terminals_in(harness, foreign), before + 1, "{reply}");
        assert_eq!(terminals_in(harness, own), own_before);
    });
}

fn with_assistant_pi_fixture(test: impl FnOnce(&mut crate::testing::HostHarness, u64, &Path, u32)) {
    use crate::app::view_trait::View;
    use crate::broker::pane_authority::GrantSource;
    use crate::host::env::{set_test_env, HostEnv};
    use std::os::unix::fs::PermissionsExt;

    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut harness = crate::testing::HostHarness::new();
    harness.add_focused_terminal();
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    harness
        .app
        .new_context_at_path(root.clone(), GrantSource::DesktopInput);
    assert_eq!(harness.app.router.active().root, root);

    let wrapper = fixture.path().join("pi");
    std::fs::write(
        &wrapper,
        // The background child stands in for a command Pi's bash tool runs.
        "#!/bin/sh\n/bin/pwd -P > pi-cwd\n\
         /bin/sh -c '/usr/bin/env > pi-bash-env; echo $$ > pi-bash-pid; exec /bin/sleep 60' &\n\
         /bin/cat > pi-stdin\n",
    )
    .unwrap();
    std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _env = set_test_env(HostEnv::resolve(
        [("HOME".into(), fixture.path().as_os_str().into())],
        Some(fixture.path().to_str().unwrap().to_owned()),
        None,
    ));
    harness.app.open_assistant_pane();
    let (pane, _) = harness
        .app
        .find_view_pane_by_type("assistant", None)
        .unwrap();
    let assistant = harness.assistant_mut(pane);
    assistant.start_pi_turn("context-fixture", "fixture prompt".into());
    let pid = assistant.child_call_binding().expect("Pi started").pid;
    test(&mut harness, pane, &root, pid);
}

fn assert_assistant_removal_stops_pi(delete_context: bool) {
    use crate::broker::gate::PermissionMonitor;
    use crate::broker::pane_authority::GrantSource;
    use crate::host::env::{set_test_env, HostEnv};
    use crate::platform::process::process_info;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut harness = crate::testing::HostHarness::new();
    harness.add_focused_terminal();
    let fixture = tempfile::tempdir().unwrap();
    if delete_context {
        harness
            .app
            .new_context_at_path(fixture.path().to_owned(), GrantSource::DesktopInput);
    } else {
        harness.app.new_page_right(GrantSource::DesktopInput);
    }
    let window = harness.app.active_window;
    assert_ne!(window, 0);
    let context = harness.app.router.active_idx();
    let root = harness.app.router.active().root.clone();
    let wrapper = fixture.path().join("pi");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\n/bin/sleep 120 &\nprintf '%s\\n' \"$!\" > pi-tool-pid\nwait\n",
    )
    .unwrap();
    std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _env = set_test_env(HostEnv::resolve(
        [("HOME".into(), fixture.path().as_os_str().into())],
        Some(fixture.path().to_str().unwrap().to_owned()),
        None,
    ));

    harness.app.open_assistant_pane();
    let (pane, _) = harness
        .app
        .find_view_pane_by_type("assistant", None)
        .unwrap();
    let assistant = harness.assistant_mut(pane);
    assistant.start_pi_turn("removal-fixture", "fixture prompt".into());
    let pi = assistant.pi.as_ref().unwrap().process.as_ref().unwrap();
    let (pid, start, _) = pi.binding();
    let credential = pi.call_token().unwrap().to_owned();
    let timeout = crate::testing::load_aware_timeout(Duration::from_secs(5));
    let deadline = Instant::now() + timeout;
    let (tool_pid, tool_start) = loop {
        if let Ok(contents) = std::fs::read_to_string(root.join("pi-tool-pid")) {
            if let Some((pid, info)) = contents
                .trim()
                .parse()
                .ok()
                .and_then(|pid| process_info(pid).map(|info| (pid, info)))
            {
                assert_eq!(info.ppid, pi.binding().0);
                break (pid, info.start);
            }
        }
        assert!(
            Instant::now() < deadline,
            "the Pi fixture did not start its tool child"
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    let monitor = PermissionMonitor::for_profile(harness.profile_dir()).unwrap();
    let proxy_status = || {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let monitor = monitor.clone();
        let proxy = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            crate::plexi_ai::pi_proxy::relay_test_request(socket, &monitor, "", "").unwrap();
        });
        // The empty model makes the fixture stop at validation even while authorized.
        let response = ureq::AgentBuilder::new()
            .timeout(timeout)
            .build()
            .post(&format!("http://{addr}/v1/chat/completions"))
            .set("X-Plexi-Pane-Credential", &credential)
            .set("Content-Type", "application/json")
            .send_string(r#"{"model":""}"#);
        let status = match response {
            Err(ureq::Error::Status(status, _)) => status,
            result => panic!("unexpected Pi proxy response: {result:?}"),
        };
        proxy.join().unwrap();
        status
    };
    assert_eq!(
        proxy_status(),
        400,
        "the live credential passed proxy authentication"
    );

    let held = crate::pane_ops::disposal::hold();
    if delete_context {
        harness.app.delete_context(context);
    } else {
        harness.app.delete_window(window);
    }
    assert_eq!(
        held.held_count(),
        1,
        "the removed view still awaits disposal"
    );
    assert_eq!(
        proxy_status(),
        401,
        "the removed Assistant must fail authentication before disposal"
    );

    let deadline = Instant::now() + timeout;
    for (pid, start) in [(pid, start), (tool_pid, tool_start)] {
        while process_info(pid).is_some_and(|info| info.start == start) {
            assert!(
                Instant::now() < deadline,
                "Pi group member {pid} survived logical removal"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Stint 2124: an install from before the `[agents]` table opens the
/// Assistant, sends, and reads a paste-ready `[agents.default]` and the file.
#[test]
fn assistant_without_a_default_entry_shows_the_paste_ready_entry() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut harness = crate::testing::HostHarness::new();
    harness.add_focused_terminal();
    harness.app.open_assistant_pane();
    let (pane, _) = harness
        .app
        .find_view_pane_by_type("assistant", None)
        .unwrap();
    let assistant = harness.assistant_mut(pane);
    assistant.agent_entries = |_| crate::config::AgentEntries::default();
    assistant.model.composer = "hello".into();
    let effects = assistant.model.submit();
    assistant.execute_effects(effects);

    let expected = format!(
        "no [agents.default] entry in {}; none are configured. Add this to it:\n{}",
        crate::config::config_path().display(),
        crate::config::agent_snippet(crate::config::DEFAULT_AGENT_ENTRY)
    );
    assert!(
        assistant
            .model
            .turns
            .iter()
            .any(|turn| turn.text.contains(&expected)),
        "{:?}",
        assistant
            .model
            .turns
            .iter()
            .map(|turn| &turn.text)
            .collect::<Vec<_>>()
    );
    assert!(
        assistant.pi.as_ref().unwrap().process.is_none(),
        "no Pi starts without an entry"
    );
}

/// Stint 2124: the Assistant starts Pi on its `default` entry's flags, and
/// `/model <entry>` switches the running Pi over RPC with no virtual model.
#[test]
fn assistant_model_command_switches_running_pi_to_the_named_entry() {
    use crate::broker::pane_authority::GrantSource;
    use crate::host::env::{set_test_env, HostEnv};
    use std::os::unix::fs::PermissionsExt;

    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut harness = crate::testing::HostHarness::new();
    harness.add_focused_terminal();
    let fixture = tempfile::tempdir().unwrap();
    harness
        .app
        .new_context_at_path(fixture.path().to_owned(), GrantSource::DesktopInput);
    let root = harness.app.router.active().root.clone();
    let config = crate::config::workspace_config_path(&root);
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        "[agents.default]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"vendor/quick\"\nthinking = \"low\"\n\n\
         [agents.deep]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"vendor/deep\"\nthinking = \"high\"\n",
    )
    .unwrap();
    // Records its argv and every RPC line Plexi sends it.
    let wrapper = fixture.path().join("pi");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > pi-argv\nexec /bin/cat > pi-rpc-in\n",
    )
    .unwrap();
    std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _env = set_test_env(HostEnv::resolve(
        [("HOME".into(), fixture.path().as_os_str().into())],
        Some(fixture.path().to_str().unwrap().to_owned()),
        None,
    ));

    harness.app.open_assistant_pane();
    let (pane, _) = harness
        .app
        .find_view_pane_by_type("assistant", None)
        .unwrap();
    let assistant = harness.assistant_mut(pane);
    assistant.start_pi_turn("model-fixture", "fixture prompt".into());
    assistant.model.composer = "/model deep".into();
    let effects = assistant.model.submit();
    assistant.execute_effects(effects);

    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    let sent = loop {
        let sent = std::fs::read_to_string(root.join("pi-rpc-in")).unwrap_or_default();
        if sent.contains("set_thinking_level") {
            break sent;
        }
        assert!(
            Instant::now() < deadline,
            "Pi never got the model switch: {sent}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let argv = std::fs::read_to_string(root.join("pi-argv")).unwrap();
    assert!(
        argv.contains("--provider\nopenrouter\n--model\nvendor/quick\n--thinking\nlow\n"),
        "{argv}"
    );
    let records: Vec<Value> = sent
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let switch = records
        .iter()
        .find(|r| r["type"] == "set_model")
        .expect("set_model");
    assert_eq!(switch["provider"], "openrouter");
    assert_eq!(switch["modelId"], "vendor/deep");
    let thinking = records
        .iter()
        .find(|r| r["type"] == "set_thinking_level")
        .expect("set_thinking_level");
    assert_eq!(thinking["level"], "high");
}

/// A host harness whose Assistant pane runs installed Pi 1.7 against the
/// offline fixture provider. Bind every field: the guards must outlive the harness.
struct FixtureAssistant {
    harness: crate::testing::HostHarness,
    pane: u64,
    terminal: u64,
    _env: crate::host::env::TestEnvGuard,
    _experiments: crate::release::TestExperimentsGuard,
    _fixture: tempfile::TempDir,
}

fn fixture_assistant() -> FixtureAssistant {
    use crate::host::env::{set_test_env, HostEnv};
    use std::os::unix::fs::PermissionsExt;

    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut harness = crate::testing::HostHarness::new();
    let terminal = harness.add_focused_terminal();
    let fixture = tempfile::tempdir().unwrap();
    let extension = fixture.path().join("proof.ts");
    std::fs::write(
        &extension,
        include_str!("../../tests/fixtures/pi-rpc-provider.ts"),
    )
    .unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let installed = installed_pi(&path);
    let quote = |path: &Path| crate::host::shell::shell_quote(path.to_str().unwrap());
    let wrapper = fixture.path().join("pi");
    std::fs::write(&wrapper, format!(
        "#!/bin/sh\nexport PI_OFFLINE=1 PLEXI_CLI_BIN=/usr/bin/false\nexec {} \"$@\" -e {} --provider rpc-proof --model fixture\n",
        quote(&installed), quote(&extension)
    )).unwrap();
    std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(fixture.path().to_owned()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let _env = set_test_env(HostEnv::resolve(
        [("HOME".into(), fixture.path().as_os_str().into())],
        Some(path.into_string().unwrap()),
        None,
    ));
    harness.app.open_assistant_pane();
    let (pane, _) = harness
        .app
        .find_view_pane_by_type("assistant", None)
        .unwrap();
    assert_ne!(pane, terminal);
    FixtureAssistant {
        harness,
        pane,
        terminal,
        _env,
        _experiments,
        _fixture: fixture,
    }
}

#[test]
#[ignore = "requires installed Pi 1.7 on PATH; uses an isolated offline fixture model"]
fn installed_pi_rpc_assistant_lists_the_workspace_with_pi_ls_without_asking() {
    let FixtureAssistant {
        mut harness,
        pane,
        _env,
        _experiments,
        _fixture,
        ..
    } = fixture_assistant();
    let assistant = harness.assistant_mut(pane);
    let effects = assistant.model.submit_prompt("show ls".into());
    assistant.execute_effects(effects);
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(12));
    let result = loop {
        harness.assistant_mut(pane).pump_pi();
        assert!(
            harness
                .assistant_mut(pane)
                .pi
                .as_ref()
                .unwrap()
                .dialogs
                .is_empty(),
            "Pi's ls inside the workspace raised an approval"
        );
        harness.run_frames(1);
        if let Some(result) = harness
            .app
            .pane_results
            .get(&pane)
            .and_then(|state| state.committed.as_ref())
        {
            break result.clone();
        }
        assert!(Instant::now() < deadline, "Pi ls turn did not settle");
        std::thread::sleep(Duration::from_millis(10));
    };
    let text = result["text"].as_str().unwrap();
    assert!(text.starts_with("ls ran: "), "unexpected reply: {text}");
}

#[test]
#[ignore = "requires installed Pi 1.7 on PATH; uses an isolated offline fixture model"]
fn installed_pi_rpc_assistant_files_a_waiting_bash_approval_in_needs_you() {
    let FixtureAssistant {
        mut harness,
        pane,
        _env,
        _experiments,
        _fixture,
        ..
    } = fixture_assistant();
    let rows = |pane: u64| {
        crate::app::attention_queue::open_needs_you_items()
            .into_iter()
            .filter(|row| row.details.as_ref().and_then(|d| d.pane_id) == Some(pane))
            .map(|row| (row.kind, row.summary))
            .collect::<Vec<_>>()
    };
    let wait_for_approval = |harness: &mut crate::testing::HostHarness| {
        let assistant = harness.assistant_mut(pane);
        let effects = assistant.model.submit_prompt("show bash".into());
        assistant.execute_effects(effects);
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(12));
        while harness
            .assistant_mut(pane)
            .pi
            .as_ref()
            .unwrap()
            .dialogs
            .is_empty()
        {
            harness.assistant_mut(pane).pump_pi();
            assert!(Instant::now() < deadline, "Pi bash approval did not arrive");
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    wait_for_approval(&mut harness);
    assert_eq!(
        rows(pane),
        [(
            crate::broker::gate::NeedsYouKind::Question,
            "Allow bash?".to_owned()
        )]
    );
    // The row points at the pane; the socket can neither answer Pi through it
    // nor, by dismissing it, settle Pi's confirm.
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let id = crate::app::attention_queue::open_needs_you_items()
        .into_iter()
        .find(|row| row.details.as_ref().and_then(|d| d.pane_id) == Some(pane))
        .unwrap()
        .id;
    use crate::broker::gate::{NeedsYouResolveError, ResolveSurface};
    assert_eq!(
        monitor
            .resolve_needs_you_from(&id, true, ResolveSurface::Socket)
            .unwrap_err(),
        NeedsYouResolveError::Refused
    );
    monitor
        .resolve_needs_you_from(&id, false, ResolveSurface::Socket)
        .unwrap();
    assert_eq!(rows(pane), []);
    let settle = Instant::now() + Duration::from_millis(500);
    while Instant::now() < settle {
        harness.assistant_mut(pane).pump_pi();
        harness.run_frames(1);
        std::thread::sleep(Duration::from_millis(10));
    }
    let assistant = harness.assistant_mut(pane);
    assert_eq!(assistant.pi.as_ref().unwrap().dialogs.len(), 1);
    assert!(assistant.model.streaming.in_flight);
    // Only the click in the pane answers Pi.
    harness
        .assistant_mut(pane)
        .answer_pi_dialog(super::pi_events::DialogAnswer::Confirm(false));
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(12));
    while harness.assistant_mut(pane).model.streaming.in_flight {
        harness.assistant_mut(pane).pump_pi();
        assert!(Instant::now() < deadline, "denied bash turn did not settle");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(rows(pane), []);

    wait_for_approval(&mut harness);
    assert_eq!(rows(pane).len(), 1);
    harness.app.close_pane_by_id(pane);
    assert_eq!(rows(pane), []);
}

#[test]
#[ignore = "requires installed Pi 1.7 on PATH; uses an isolated offline fixture model"]
fn installed_pi_rpc_prompt_stream_abort_resume_from_assistant_pane() {
    use crate::app::view_trait::View;
    use crate::broker::caller::PeerWitness;
    use crate::broker::gate::PermissionMonitor;

    let FixtureAssistant {
        mut harness,
        pane,
        terminal,
        _env,
        _experiments,
        _fixture,
    } = fixture_assistant();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let assistant = harness.assistant_mut(pane);
    let effects = assistant.model.submit_prompt("show select".into());
    assistant.execute_effects(effects);
    let pid = assistant.child_call_binding().expect("Pi child").pid;
    let token = assistant
        .pi
        .as_ref()
        .unwrap()
        .process
        .as_ref()
        .unwrap()
        .call_token()
        .unwrap()
        .to_owned();
    let peer = PeerWitness::for_live_pids(&[pid]);
    let caller = harness.app.classify_socket_peer(Some(&peer));
    assert_eq!(caller.pane().unwrap().terminal_pane, pane);
    let verified = monitor.authenticate_call(&caller, Some(&token)).unwrap();
    assert_eq!(verified.pane_id, Some(pane));
    let authority = harness.app.pane_authority(pane).unwrap();
    assert!(!authority.grant().is_desktop());
    assert_ne!(
        harness.app.pane_principal(pane),
        harness.app.pane_principal(terminal)
    );

    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(12));
    loop {
        let assistant = harness.assistant_mut(pane);
        assistant.pump_pi();
        if !assistant.pi.as_ref().unwrap().dialogs.is_empty() {
            assistant.answer_pi_dialog(super::pi_events::DialogAnswer::Value("Green".into()));
            break;
        }
        assert!(
            assistant.model.streaming.in_flight,
            "unexpected transcript: {:?}",
            assistant.model.turns
        );
        assert!(Instant::now() < deadline, "Pi select dialog did not arrive");
        std::thread::sleep(Duration::from_millis(10));
    }
    loop {
        harness.run_frames(1);
        if let Some(result) = harness
            .app
            .pane_results
            .get(&pane)
            .and_then(|state| state.committed.as_ref())
        {
            assert_eq!(result["turn"], 1);
            assert_eq!(result["text"], "Pi RPC fixture reply.");
            break;
        }
        assert!(Instant::now() < deadline, "Pi turn did not settle");
        std::thread::sleep(Duration::from_millis(10));
    }

    let original = harness.assistant_mut(pane).model.conversation_id.clone();
    for command in ["/new Fixture notes", "/clear"] {
        let assistant = harness.assistant_mut(pane);
        let prior = assistant.model.conversation_id.clone();
        assistant.model.composer = command.into();
        let effects = assistant.model.submit();
        assistant.execute_effects(effects);
        assert_eq!(
            assistant.model.conversation_id, prior,
            "{command} switched before Pi replied"
        );
        assert!(assistant
            .submit_desktop_turn("Too early".into(), "test".into(), String::new(), None, None)
            .unwrap_err()
            .contains("Wait for the Pi session command"));
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
        while assistant.model.conversation_id == prior {
            assistant.pump_pi();
            assert!(
                Instant::now() < deadline,
                "{command} did not switch: {:?}",
                assistant.model.turns
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!assistant
            .model
            .turns
            .iter()
            .any(|turn| turn.text == "show select"));
        assert_eq!(
            assistant.model.session_name.as_deref(),
            (command == "/new Fixture notes").then_some("Fixture notes")
        );
        assert_eq!(assistant.child_call_binding().unwrap().pid, pid);
    }

    let assistant = harness.assistant_mut(pane);
    let current = assistant.model.conversation_id.clone();
    assistant.model.composer = format!("/resume {original}");
    let effects = assistant.model.submit();
    assistant.execute_effects(effects);
    assert_eq!(assistant.model.conversation_id, current);
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    while assistant.model.conversation_id != original {
        assistant.pump_pi();
        assert!(
            Instant::now() < deadline,
            "/resume did not switch: {:?}",
            assistant.model.turns
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(assistant
        .model
        .turns
        .iter()
        .any(|turn| turn.text == "show select"));
    assert_eq!(assistant.child_call_binding().unwrap().pid, pid);

    assistant.model.composer = "/compact".into();
    let effects = assistant.model.submit();
    assistant.execute_effects(effects);
    assert_eq!(
        assistant.model.compaction,
        super::model::CompactionState::Compacting
    );
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    while assistant.model.compaction == super::model::CompactionState::Compacting {
        assistant.pump_pi();
        assert!(Instant::now() < deadline, "/compact never settled");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(assistant.model.conversation_id, original);
    assert!(assistant
        .model
        .turns
        .last()
        .unwrap()
        .text
        .starts_with("Pi "));

    assistant.model.composer = "/help".into();
    let effects = assistant.model.submit();
    assistant.execute_effects(effects);
    let help = &assistant.model.turns.last().unwrap().text;
    assert!(help.contains("/compact"));
    assert!(!help.contains("/rewind"));

    drop(harness);
    assert!(authority.is_revoked());
    assert!(monitor.authenticate_call(&caller, Some(&token)).is_err());
}

fn installed_pi(path: &std::ffi::OsStr) -> std::path::PathBuf {
    std::env::split_paths(path)
        .map(|dir| dir.join("pi"))
        .find(|pi| pi.is_absolute() && pi.is_file())
        .expect("installed Pi on PATH")
}

#[test]
#[ignore = "requires installed Pi 1.7 on PATH; uses a loopback fake OpenRouter"]
fn installed_pi_rpc_completes_assistant_turn_through_openrouter_proxy() {
    use super::pi_events::{Event, TurnResult};
    use super::pi_runtime::PiProcess;
    use crate::broker::gate::{PermissionMonitor, ASSISTANT_AI_LEDGER_ID};
    use crate::broker::pane_authority::CredentialScope;
    use crate::host::env::{set_test_env, HostEnv};
    use crate::mcp_http::{read_json_post, JsonPostAuthError, RequestOutcome};
    use crate::plexi_ai::{ledger, pi_proxy};
    use std::io::ErrorKind;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    const KEY: &str = "host-only-openrouter-fixture-key";
    const PROMPT: &str = "Say hello from the Assistant proxy fixture.";
    const REPLY: &str = "Hello through the Plexi proxy.";
    let profile = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
    let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let installed = installed_pi(&path);
    let quoted_pi = crate::host::shell::shell_quote(installed.to_str().unwrap());
    let wrapper = profile.path().join("pi");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             test -z \"${{OPENROUTER_API_KEY+x}}${{PLEXI_TEST_OPENROUTER_API_KEY+x}}${{PLEXI_TERMINAL_ENV_VALUE_OPENROUTER_API_KEY+x}}\" || exit 78\n\
             export PI_OFFLINE=1 PLEXI_CLI_BIN=/usr/bin/false\n\
             exec {quoted_pi} \"$@\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(profile.path().to_owned()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let _env = set_test_env(HostEnv::resolve(
        [
            ("HOME".into(), profile.path().as_os_str().into()),
            ("OPENROUTER_API_KEY".into(), KEY.into()),
            ("PLEXI_TEST_OPENROUTER_API_KEY".into(), KEY.into()),
            (
                "PLEXI_TERMINAL_ENV_VALUE_OPENROUTER_API_KEY".into(),
                KEY.into(),
            ),
        ],
        Some(path.into_string().unwrap()),
        None,
    ));

    let proxy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = proxy.local_addr().unwrap().port();
    let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        upstream.local_addr().unwrap()
    );
    let timeout = crate::testing::load_aware_timeout(Duration::from_secs(15));
    let deadline = Instant::now() + timeout;
    let accept = move |listener: TcpListener, name: &str| {
        listener.set_nonblocking(true).unwrap();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    break stream;
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("waiting for the {name} request: {err}"),
            }
        }
    };
    let provider = std::thread::spawn(move || {
        let mut stream = accept(upstream, "fake OpenRouter");
        let request = read_json_post(&stream, "/v1/chat/completions", None, timeout, |key| {
            assert!(key == KEY, "fake upstream did not receive the host's key");
            Ok::<_, JsonPostAuthError>(())
        })
        .unwrap();
        let RequestOutcome::Json { body, .. } = request else {
            panic!("fake OpenRouter did not receive an authenticated chat request");
        };
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert!(body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user"
                && message["content"].to_string().contains(PROMPT)));
        let model = body["model"].as_str().unwrap();
        let chunk = json!({
            "id": "gen-assistant-proxy-fixture", "object": "chat.completion.chunk",
            "created": 0, "model": model,
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": REPLY},
                         "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3, "cost": 0.02}
        });
        let reply = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
        model.to_owned()
    });
    let relay_profile = profile.path().to_owned();
    let relay_monitor = monitor.clone();
    let relay = std::thread::spawn(move || {
        let _profile = crate::config::set_test_profile_dir(relay_profile);
        let stream = accept(proxy, "Plexi proxy");
        pi_proxy::relay_test_request(stream, &relay_monitor, &endpoint, KEY).unwrap();
    });
    let pi = pi_proxy::with_test_port(port, || {
        PiProcess::start(
            profile.path(),
            CredentialScope {
                context_id: 1,
                workspace_root: workspace.path().to_owned(),
            },
            42,
            &uuid::Uuid::new_v4().to_string(),
            monitor,
            None,
            &crate::config::PiTarget {
                provider: "openrouter".into(),
                model: "openai/gpt-4o-mini".into(),
                thinking: "off".into(),
                base_url: None,
            },
        )
    })
    .unwrap();
    pi.send_prompt("assistant-proxy-fixture", PROMPT.into())
        .unwrap();
    let mut text = String::new();
    let mut started = false;
    loop {
        match pi
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("wait for Assistant Pi events")
        {
            Event::TurnStarted => started = true,
            Event::TextDelta(delta) => text.push_str(&delta),
            Event::TurnResult(result) => {
                assert_eq!(result, TurnResult::Completed);
                break;
            }
            Event::Error(error) => panic!("Assistant Pi rejected the prompt: {error}"),
            Event::Exited => panic!("Assistant Pi exited before completing the prompt"),
            _ => {}
        }
    }
    assert!(started);
    assert_eq!(text, REPLY);
    relay.join().unwrap();
    let model = provider.join().unwrap();
    let rows = std::fs::read_to_string(ledger::ledger_path()).unwrap();
    let row: Value = serde_json::from_str(rows.trim()).unwrap();
    assert_eq!(row["plugin_id"], ASSISTANT_AI_LEDGER_ID);
    assert_eq!(
        model, "openai/gpt-4o-mini",
        "Pi runs on the entry it was started with"
    );
    assert_eq!(row["model"], model);
    assert_eq!(row["input_tokens"], 7);
    assert_eq!(row["output_tokens"], 3);
    assert_eq!(row["cost_usd"], 0.02);
}

/// Stint 2119: an Assistant turn on a keyless `openai-compatible` entry
/// goes Pi -> the host proxy -> the entry's `base_url` and streams text; the
/// upstream sees no `Authorization` header and no secret is resolved.
#[test]
#[ignore = "requires installed Pi 1.7 on PATH; uses a loopback fake OpenAI-compatible server"]
fn installed_pi_rpc_completes_assistant_turn_through_proxy_to_openai_compatible_base_url() {
    use super::pi_events::{Event, TurnResult};
    use super::pi_runtime::PiProcess;
    use crate::broker::gate::PermissionMonitor;
    use crate::broker::pane_authority::CredentialScope;
    use crate::host::env::{set_test_env, HostEnv};
    use crate::plexi_ai::{ledger, pi_proxy};
    use std::io::{ErrorKind, Read};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    const PROMPT: &str = "Say hello from the local endpoint fixture.";
    const REPLY: &str = "Hello from a local OpenAI-compatible server.";
    const MODEL: &str = "qwen2.5-coder:7b";
    let profile = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
    let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let installed = installed_pi(&path);
    let wrapper = profile.path().join("pi");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport PI_OFFLINE=1 PLEXI_CLI_BIN=/usr/bin/false\nexec {} \"$@\"\n",
            crate::host::shell::shell_quote(installed.to_str().unwrap())
        ),
    )
    .unwrap();
    std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(profile.path().to_owned()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let _env = set_test_env(HostEnv::resolve(
        [("HOME".into(), profile.path().as_os_str().into())],
        Some(path.into_string().unwrap()),
        None,
    ));

    let proxy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = proxy.local_addr().unwrap().port();
    let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base_url = format!("http://{}/local/v1", upstream.local_addr().unwrap());
    let timeout = crate::testing::load_aware_timeout(Duration::from_secs(15));
    let deadline = Instant::now() + timeout;
    let accept = move |listener: TcpListener, name: &str| {
        listener.set_nonblocking(true).unwrap();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    break stream;
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("waiting for the {name} request: {err}"),
            }
        }
    };
    let provider = std::thread::spawn(move || {
        let mut stream = accept(upstream, "fake OpenAI-compatible server");
        let mut reader = BufReader::new(&mut stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut bytes = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            let lower = line.to_ascii_lowercase();
            assert!(!lower.starts_with("authorization:"), "{line}");
            if let Some(value) = lower.strip_prefix("content-length:") {
                bytes = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; bytes];
        reader.read_exact(&mut body).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert!(body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user"
                && message["content"].to_string().contains(PROMPT)));
        let chunk = json!({
            "id": "local-fixture", "object": "chat.completion.chunk", "created": 0,
            "model": body["model"],
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": REPLY},
                         "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 6, "completion_tokens": 4}
        });
        let reply = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
        (request_line, body["model"].as_str().unwrap().to_owned())
    });
    let relay_profile = profile.path().to_owned();
    let relay_monitor = monitor.clone();
    let relay = std::thread::spawn(move || {
        let _profile = crate::config::set_test_profile_dir(relay_profile);
        let stream = accept(proxy, "Plexi proxy");
        // No OpenRouter endpoint or key: the credential's route names the URL.
        pi_proxy::relay_test_request(stream, &relay_monitor, "", "").unwrap();
    });
    let pi = pi_proxy::with_test_port(port, || {
        PiProcess::start(
            profile.path(),
            CredentialScope {
                context_id: 1,
                workspace_root: workspace.path().to_owned(),
            },
            42,
            &uuid::Uuid::new_v4().to_string(),
            monitor,
            None,
            &crate::config::PiTarget {
                provider: "openai-compatible".into(),
                model: MODEL.into(),
                thinking: "off".into(),
                base_url: Some(base_url),
            },
        )
    })
    .unwrap();
    pi.send_prompt("assistant-compatible-fixture", PROMPT.into())
        .unwrap();
    let mut text = String::new();
    loop {
        match pi
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("wait for Assistant Pi events")
        {
            Event::TextDelta(delta) => text.push_str(&delta),
            Event::TurnResult(result) => {
                assert_eq!(result, TurnResult::Completed);
                break;
            }
            Event::Error(error) => panic!("Assistant Pi rejected the prompt: {error}"),
            Event::Exited => panic!("Assistant Pi exited before completing the prompt"),
            _ => {}
        }
    }
    assert_eq!(text, REPLY);
    relay.join().unwrap();
    let (request_line, model) = provider.join().unwrap();
    assert!(
        request_line.starts_with("POST /local/v1/chat/completions "),
        "{request_line}"
    );
    assert_eq!(model, MODEL);
    let rows = std::fs::read_to_string(ledger::ledger_path()).unwrap();
    let row: Value = serde_json::from_str(rows.trim()).unwrap();
    assert_eq!(row["backend"], "openai-compatible");
    assert_eq!(row["model"], MODEL);
}

#[test]
#[ignore = "requires installed Pi 1.7 on PATH; uses an isolated offline fixture model"]
fn installed_pi_rpc_prompt_stream_abort_resume_terminal_question_reports_needs_you() {
    let mut harness = crate::testing::HostHarness::new();
    let pane = harness.add_focused_terminal();
    let fixture = tempfile::tempdir().unwrap();
    let extension = fixture.path().join("proof.ts");
    std::fs::write(
        &extension,
        include_str!("../../tests/fixtures/pi-rpc-provider.ts"),
    )
    .unwrap();
    let package = crate::cli::agent::provision_pi_package(&crate::config::config_dir()).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let installed = installed_pi(&path);
    let quote = |path: &Path| crate::host::shell::shell_quote(path.to_str().unwrap());
    use std::os::unix::fs::PermissionsExt;
    let launch = fixture.path().join("launch-pi");
    std::fs::write(&launch, format!(
        "#!/bin/sh\nexec /usr/bin/env -i HOME={} PATH={} TERM=xterm-256color PI_PROGRAM_STATUS=1 \
         PLEXI_CLI_BIN=/usr/bin/false {} --offline --no-approve --no-session --agent-dir {} \
         --no-extensions -e {} -e {} --provider rpc-proof --model fixture -- 'show native question'\n",
        quote(fixture.path()),
        crate::host::shell::shell_quote(path.to_str().unwrap()),
        quote(&installed),
        quote(&fixture.path().join("agent")),
        quote(&package),
        quote(&extension),
    )).unwrap();
    std::fs::set_permissions(&launch, std::fs::Permissions::from_mode(0o700)).unwrap();
    let command = format!("exec {}\r", quote(&launch));
    harness
        .terminal_backend(pane)
        .process_command(egui_term::BackendCommand::Write(command.into_bytes()));
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(12));
    loop {
        harness.app.last_notify_poll = Instant::now() - Duration::from_secs(2);
        harness.run_frames(1);
        let terminal = harness.app.terminal_incarnation(pane).unwrap();
        if let Some(report) = &terminal.reported_7501 {
            if report.state == plexi_protocol::AgentState::NeedsYou {
                assert_eq!(
                    report.detail.as_deref(),
                    Some("question: Which fixture color?")
                );
                break;
            }
        }
        if Instant::now() >= deadline {
            let report = terminal.reported_7501.clone();
            let tail = harness.terminal_backend(pane).capture_lines(12);
            panic!("Pi did not report the question through OSC 7501: {report:?}; terminal tail {tail:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Stint 2123: the Assistant's Pi is default-deny for `config_open`. The
/// Assistant socket gate (stint 2108) refuses it before the handler runs, so
/// nothing opens. A stand-in `pi` that only stays alive gives it a pid.
#[test]
fn the_assistants_pi_cannot_open_config_through_the_socket() {
    use crate::app::view_trait::View;
    use crate::broker::caller::PeerWitness;
    use crate::host::env::{set_test_env, HostEnv};
    use std::os::unix::fs::PermissionsExt;

    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut harness = crate::testing::HostHarness::new();
    harness.add_focused_terminal();
    let fixture = tempfile::tempdir().unwrap();
    let pi = fixture.path().join("pi");
    std::fs::write(&pi, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _env = set_test_env(HostEnv::resolve(
        [("HOME".into(), fixture.path().as_os_str().into())],
        Some(format!("{}:/usr/bin:/bin", fixture.path().display())),
        None,
    ));
    harness.app.open_assistant_pane();
    let (pane, _) = harness
        .app
        .find_view_pane_by_type("assistant", None)
        .unwrap();
    let assistant = harness.assistant_mut(pane);
    let effects = assistant.model.submit_prompt("hello".into());
    assistant.execute_effects(effects);
    let pid = assistant
        .child_call_binding()
        .expect("the stand-in Pi is bound")
        .pid;
    let peer = PeerWitness::for_live_pids(&[pid]);
    let caller = harness.app.classify_socket_peer(Some(&peer));
    assert_eq!(caller.pane().unwrap().terminal_pane, pane);

    let panes = |h: &crate::testing::HostHarness| {
        h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>()
    };
    let before = panes(&harness);
    let reply = crate::testing::socket_policy_tests::send(
        &mut harness,
        json!({"type": "config_open", "scope": "global"}),
        Some(peer),
    );
    assert_eq!(reply["error_code"], "permission_denied", "{reply}");
    assert_eq!(reply["status"], "denied", "{reply}");
    assert_eq!(panes(&harness), before, "nothing opened for the Assistant");
    assert!(
        !crate::app::socket_policy::ASSISTANT_TOOLS
            .iter()
            .any(|(tool, _)| tool.contains("config")),
        "no Assistant host tool reaches config_open"
    );
    harness.app.close_pane_by_id(pane);
}

fn bash_prompt(id: &str) -> super::pi_events::Event {
    super::pi_events::Event::ApprovalNeeded {
        id: id.into(),
        title: "Allow bash?".into(),
        message: "{\n  \"command\": \"cargo test\"\n}".into(),
    }
}

/// Raise a Pi bash prompt in `pane` and report whether it waits for a person.
fn bash_prompt_waits(harness: &mut crate::testing::HostHarness, pane: u64, id: &str) -> bool {
    let assistant = harness.assistant_mut(pane);
    assistant.apply_pi_event(bash_prompt(id));
    let pi = assistant.pi.as_mut().unwrap();
    assert!(
        pi.process.is_some(),
        "answering must not fail the Pi process"
    );
    let waiting = !pi.dialogs.is_empty();
    pi.dialogs.clear();
    waiting
}

/// Stint 2120: Trust this context answers Pi's bash prompt without a
/// prompt, Ask prompts, and the choice is kept per context across reopen.
#[test]
fn assistant_tool_modes_are_kept_per_context_and_revocable() {
    use crate::config::AssistantToolMode::{Ask, TrustContext};

    with_assistant_pi_fixture(|harness, pane, root, _| {
        let context = harness.app.router.active().context_id;
        harness.run_frames(2);
        let pi = harness.assistant_mut(pane).pi.as_ref().unwrap();
        assert_eq!(pi.tool_mode(), Ask);
        assert!(pi.trust_offer_due(), "the first open offers trust");
        assert!(bash_prompt_waits(harness, pane, "ask-1"), "Ask prompts");

        harness.assistant_mut(pane).choose_tool_mode(TrustContext);
        harness.run_frames(2);
        assert_eq!(
            harness.app.assistant_tool_modes.get(&context),
            Some(&TrustContext)
        );
        assert!(!harness
            .assistant_mut(pane)
            .pi
            .as_ref()
            .unwrap()
            .trust_offer_due());
        assert!(
            !bash_prompt_waits(harness, pane, "trust-1"),
            "Trust answers bash"
        );

        // A file tool aimed outside the context still asks in Trust.
        let assistant = harness.assistant_mut(pane);
        assistant.apply_pi_event(super::pi_events::Event::ApprovalNeeded {
            id: "outside".into(),
            title: "Allow write?".into(),
            message: r#"{"path":"/etc/hosts"}"#.into(),
        });
        assert_eq!(assistant.pi.as_ref().unwrap().dialogs.len(), 1);
        assistant.pi.as_mut().unwrap().dialogs.clear();

        // Reopen: the new Assistant in this context keeps Trust.
        harness.app.close_pane_by_id(pane);
        harness.app.open_assistant_pane();
        let (reopened, _) = harness
            .app
            .find_view_pane_by_type("assistant", Some(context))
            .unwrap();
        harness.run_frames(2);
        let pi = harness.assistant_mut(reopened).pi.as_ref().unwrap();
        assert_eq!(pi.tool_mode(), TrustContext);
        assert!(!pi.trust_offer_due());

        // Another context asks again.
        let other_root = root.parent().unwrap().join("other-2120");
        std::fs::create_dir(&other_root).unwrap();
        harness.app.new_context_at_path(
            other_root,
            crate::broker::pane_authority::GrantSource::DesktopInput,
        );
        harness.app.open_assistant_pane();
        let other_context = harness.app.router.active().context_id;
        let (other, _) = harness
            .app
            .find_view_pane_by_type("assistant", Some(other_context))
            .unwrap();
        harness.run_frames(2);
        let pi = harness.assistant_mut(other).pi.as_ref().unwrap();
        assert_eq!(pi.tool_mode(), Ask);
        assert!(pi.trust_offer_due(), "a second context offers trust again");

        // Revoke restores prompting in the first context.
        harness.assistant_mut(reopened).choose_tool_mode(Ask);
        harness.run_frames(2);
        assert_eq!(harness.app.assistant_tool_modes.get(&context), Some(&Ask));
        assert_eq!(
            harness
                .assistant_mut(reopened)
                .pi
                .as_ref()
                .unwrap()
                .tool_mode(),
            Ask
        );
    });
}

/// Stint 2120: Full auto answers only Pi's own tool prompts. A cross-context
/// action from the same Pi still raises host consent and stays pending, and
/// a secret read is still refused.
#[test]
fn full_auto_leaves_host_consents_asking() {
    use crate::broker::caller::PeerWitness;
    use crate::broker::gate::PermissionMonitor;
    use crate::broker::pane_authority::GrantSource;
    use crate::testing::socket_policy_tests::send;

    with_assistant_pi_fixture(|harness, pane, root, pid| {
        harness
            .assistant_mut(pane)
            .choose_tool_mode(crate::config::AssistantToolMode::FullAuto);
        harness.run_frames(2);
        assert!(
            !bash_prompt_waits(harness, pane, "auto-1"),
            "Full auto answers bash"
        );

        let peer = PeerWitness::for_live_pids(&[pid]);
        let foreign_root = root.parent().unwrap().join("foreign-2120");
        std::fs::create_dir(&foreign_root).unwrap();
        harness
            .app
            .new_context_at_path(foreign_root, GrantSource::DesktopInput);
        let foreign = harness.add_test_pane();
        let reply = send(
            harness,
            json!({"type":"get_pane_state", "pane_id":foreign}),
            Some(peer.clone()),
        );
        assert_eq!(reply["error_code"], "approval_required", "{reply}");
        // The Assistant's socket refuses a secret read outright; no mode lifts that.
        let secret = send(
            harness,
            json!({"type":"secret_get","name":"KEY_2120","workspace_root":root}),
            Some(peer.clone()),
        );
        assert_eq!(secret["error_code"], "permission_denied", "{secret}");
        // Secrets for a command in another context go to the broker's consent.
        let foreign_root = harness.app.router.active().root.clone();
        let run = send(
            harness,
            json!({"type":"run_secrets", "cwd":foreign_root,
                "workspace_root":crate::cli::resolve_commands_workspace_root(&foreign_root),
                "command":"missing-2120-test-command"}),
            Some(peer.clone()),
        );
        assert_eq!(run["error_code"], "approval_required", "{run}");

        harness.run_frames(4);
        let monitor = PermissionMonitor::for_profile(harness.profile_dir()).unwrap();
        let pending: Vec<_> = monitor
            .host_records()
            .pending()
            .into_iter()
            .map(|pending| pending.tool)
            .collect();
        assert!(
            pending
                .iter()
                .any(|tool| tool == crate::broker::gate::ASSISTANT_CROSS_CONTEXT_TOOL),
            "{pending:?}"
        );
    });
}

/// Stint 2120 review: Trust was given to a folder. Re-rooting the context
/// clears it, offers trust again, and the running Pi stops being waived.
#[test]
fn re_rooting_a_context_drops_its_trust() {
    use crate::config::AssistantToolMode::{Ask, TrustContext};

    with_assistant_pi_fixture(|harness, pane, root, _| {
        let context = harness.app.router.active().context_id;
        harness.assistant_mut(pane).choose_tool_mode(TrustContext);
        harness.run_frames(2);
        assert!(!bash_prompt_waits(harness, pane, "before"), "trusted");

        let moved = root.parent().unwrap().join("moved-2120");
        std::fs::create_dir(&moved).unwrap();
        harness.app.set_context_root(moved, Some(context));
        assert_eq!(harness.app.assistant_tool_modes.get(&context), None);
        harness.run_frames(2);
        let pi = harness.assistant_mut(pane).pi.as_ref().unwrap();
        assert_eq!(pi.tool_mode(), Ask);
        assert!(
            pi.trust_offer_due(),
            "the new folder is offered trust again"
        );
        assert!(
            bash_prompt_waits(harness, pane, "after"),
            "re-rooted Pi asks"
        );

        // Trusting the new folder still does not waive the Pi that runs in the old one.
        harness.assistant_mut(pane).choose_tool_mode(TrustContext);
        harness.run_frames(2);
        assert_eq!(
            harness.app.assistant_tool_modes.get(&context),
            Some(&TrustContext)
        );
        assert!(bash_prompt_waits(harness, pane, "stale-cwd"));
    });
}

/// Stint 2120 review: only an Assistant records a mode, and a choice the
/// host has not kept never waives a prompt.
#[test]
fn only_a_kept_assistant_choice_waives_prompts() {
    use crate::config::AssistantToolMode::FullAuto;

    with_assistant_pi_fixture(|harness, pane, _, _| {
        let terminal = harness.add_test_pane();
        assert!(harness
            .app
            .windows
            .iter()
            .any(|w| w.panes.contains_key(&terminal)));
        harness
            .app
            .set_assistant_tool_mode(Some(terminal), FullAuto);
        assert!(
            harness.app.assistant_tool_modes.is_empty(),
            "a terminal records no mode"
        );

        // Chosen in the pane but not yet kept by the host: still asks.
        harness.assistant_mut(pane).choose_tool_mode(FullAuto);
        assert_eq!(
            harness.assistant_mut(pane).pi.as_ref().unwrap().tool_mode(),
            FullAuto
        );
        assert!(bash_prompt_waits(harness, pane, "unkept"));
        harness.run_frames(2);
        assert!(!bash_prompt_waits(harness, pane, "kept"));
    });
}

/// Stint 2185 review: a human Enter answers a Pi approval only when the pane
/// showing it owns input. `focus` picks the pane to focus, given the Assistant.
fn approval_enter_with_focus(
    focus: impl FnOnce(&mut crate::testing::HostHarness, u64) -> u64,
    answers: bool,
) {
    use super::pi_events::Event;
    with_assistant_pi_fixture(|harness, pane, root, _| {
        choose_ask(harness);
        harness
            .assistant_mut(pane)
            .apply_pi_event(Event::ApprovalNeeded {
                id: "focus".into(),
                title: "Allow bash?".into(),
                message: "rm -rf focus".into(),
            });
        assert!(harness.app.pane_navigate(pane));
        harness.run_frames(2);
        review_pi_approval(harness, pane);
        let focused = focus(harness, pane);
        assert!(harness.app.pane_navigate(focused));
        harness.run_frames(2);
        harness.press_key(egui::Key::Enter, egui::Modifiers::NONE);
        harness.run_frames(2);
        std::thread::sleep(Duration::from_millis(200));
        let sent = std::fs::read_to_string(root.join("pi-stdin")).unwrap_or_default();
        let pending = harness
            .assistant_mut(pane)
            .pi
            .as_ref()
            .unwrap()
            .dialogs
            .len();
        if answers {
            assert_eq!(pending, 0, "Enter in the owning pane left the ask");
            assert!(sent.contains(r#""confirmed":true"#), "stdin={sent:?}");
        } else {
            assert_eq!(
                pending, 1,
                "Enter in pane {focused} answered the ask; stdin={sent:?}"
            );
            assert!(!sent.contains("extension_ui_response"), "stdin={sent:?}");
        }
    });
}

#[test]
fn assistant_pi_approval_ignores_enter_in_the_agents_pane() {
    approval_enter_with_focus(
        |h, _| {
            h.app.open_agents_pane();
            h.run_frames(2);
            h.app
                .find_view_pane_by_type("agents", None)
                .expect("agents pane")
                .0
        },
        false,
    );
}

#[test]
fn assistant_pi_approval_ignores_enter_in_a_second_assistant() {
    approval_enter_with_focus(
        |h, _| {
            let win = h.app.active_window;
            let other = h.add_assistant_pane_in_window(win);
            h.run_frames(2);
            other
        },
        false,
    );
}

#[test]
fn assistant_pi_approval_takes_enter_in_its_own_pane() {
    approval_enter_with_focus(|_, pane| pane, true);
}
