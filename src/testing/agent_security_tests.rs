//! Stint 0788: secrets stay out of agent panes, and a pane's `secret get`
//! waits for a desktop click.

use std::path::{Path, PathBuf};

use super::socket_policy_tests::{live_secret, read_client};
use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
use plexi_protocol::HostRequest;
use crate::testing::HostHarness;
use crate::workspace::secrets::NonDestructiveStore;

fn monitor() -> std::sync::Arc<PermissionMonitor> {
    PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap()
}

fn write_workspace(root: &Path, workspace_id: &str, inject: &[&str]) {
    let dir = root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("workspace.toml"),
        format!("id = \"{workspace_id}\"\n"),
    )
    .unwrap();
    let names = inject
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        dir.join("secrets.toml"),
        format!("fallback = true\n\n[terminal.env]\ninject = [{names}]\n"),
    )
    .unwrap();
    crate::workspace::secrets::approve_workspace_for_test(root);
}

#[test]
fn secret_get_from_a_pane_files_a_click_approval_not_a_value() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let pid = h.terminal_backend(term).child_pid();
    let root = h.workspace_root();
    write_workspace(&root, "ws-0788-get", &[]);
    let canary = "secret-get-canary-0788-a1";
    crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
        .set("plexi:ws-0788-get:API_KEY_0788", canary)
        .unwrap();

    let get = serde_json::json!({"type":"secret_get","name":"API_KEY_0788","workspace_root":root});
    let peer = crate::broker::caller::PeerWitness::for_live_pids(&[pid]);
    let (client, pending) = live_secret(&mut h, get.clone(), &peer);
    assert!(!pending.input_summary.contains(canary));
    assert_eq!(pending.actor_id, format!("pane:{term}"));
    assert_eq!(pending.tool, crate::workspace::secrets::SECRET_GET_TOOL);

    // The desktop banner's Allow once is `approve_pending(Once)`.
    monitor()
        .approve_pending(&pending.pending_request_id, ApprovalChoice::Once)
        .unwrap();
    let granted = read_client(client, "approved pane get");
    assert_eq!(granted["status"], "value", "{granted}");
    assert_eq!(granted["value"], canary);

    let (next, ask) = live_secret(&mut h, get, &peer);
    assert_ne!(ask.pending_request_id, pending.pending_request_id);
    monitor()
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Deny)
        .unwrap();
    assert_eq!(read_client(next, "spent Once")["reason"], "denied");
}

#[test]
fn secret_get_without_pane_ancestry_asks_as_external() {
    let mut h = HostHarness::new();
    let root = h.workspace_root();
    write_workspace(&root, "ws-0788-nopane", &[]);
    let canary = "secret-get-canary-0788-b2";
    crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
        .set("plexi:ws-0788-nopane:API_KEY_0788", canary)
        .unwrap();
    let get = serde_json::json!({"type":"secret_get","name":"API_KEY_0788","workspace_root":root});
    let peer = crate::broker::caller::PeerWitness::for_live_pids(&[]);
    let (client, ask) = super::socket_policy_tests::live_secret(&mut h, get, &peer);
    monitor()
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Deny)
        .unwrap();
    let reply = super::socket_policy_tests::read_client(client, "detached get");
    assert_eq!(reply["reason"], "denied");
    assert!(!reply.to_string().contains(canary));
    assert!(monitor().host_records().pending().is_empty());
}

#[test]
fn agent_pane_env_carries_no_workspace_or_folder_secrets() {
    let mut h = HostHarness::new();
    let _enabled =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::FolderSecrets]);
    let root = h.workspace_root();
    write_workspace(&root, "ws-0788-env", &["INJECTED_0788"]);
    crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
        .set(
            "plexi:ws-0788-env:INJECTED_0788",
            "workspace-env-canary-0788",
        )
        .unwrap();
    crate::workspace::secrets::set_folder_secret(
        crate::workspace::secrets::folder_store(crate::broker::custody::TEST_HOST),
        "FOLDER_0788",
        &root,
        "folder-env-canary-0788",
    )
    .unwrap();

    let mut settings = |agent_pane: bool| {
        let context_env = crate::pane_ops::create::PaneContextEnv {
            context_id: 1,
            name: "ctx".to_string(),
            description: String::new(),
            root: Some(root.clone()),
            depth: 0,
        };
        let launch = h.app.terminal_launch(
            if agent_pane {
                crate::broker::pane_authority::GrantSource::OutsideProcess
            } else {
                crate::broker::pane_authority::GrantSource::DesktopInput
            },
            context_env,
            Some(root.clone()),
            None,
        );
        crate::pane_ops::construct::probes::env_at_backend_entry(launch)
    };
    let human = settings(false);
    assert_eq!(
        human.get("INJECTED_0788").map(String::as_str),
        Some("workspace-env-canary-0788")
    );
    assert_eq!(
        human.get("FOLDER_0788").map(String::as_str),
        Some("folder-env-canary-0788")
    );

    let agent = settings(true);
    for (key, value) in &agent {
        assert!(
            !value.contains("env-canary-0788"),
            "agent pane env {key} carries a secret value"
        );
    }
    assert!(!agent.contains_key("PLEXI_TERMINAL_ENV_NAMES"));
}

#[test]
fn workspace_secret_set_preserves_alias_and_terminal_injection() {
    let dir = tempfile::tempdir().unwrap();
    let _profile = crate::config::set_test_profile_dir(dir.path().join("profile"));
    let root = dir.path().join("ws");
    write_workspace(&root, "ws-0788-set", &["ALREADY_0788"]);
    let store = crate::workspace::secrets::InMemoryKeychain::new();

    use crate::workspace::secrets::manager::{mutate_secret, Mutation, SecretTarget};
    mutate_secret(
        &store,
        &monitor(),
        &SecretTarget::Workspace {
            id: "ws-0788-set".into(),
            root: root.clone(),
        },
        "friendly-0788",
        Mutation::SetRouted {
            canonical: "NEW_0788",
            value: "set-canary-0788",
        },
    )
    .unwrap();

    assert_eq!(
        store
            .get("plexi:ws-0788-set:friendly-0788")
            .as_deref()
            .map(String::as_str),
        Some("set-canary-0788")
    );
    let router = crate::workspace::secrets::WorkspaceSecrets::load(&root)
        .unwrap()
        .unwrap();
    assert_eq!(router.default["NEW_0788"], "friendly-0788");
    assert_eq!(router.terminal.env.inject, vec!["ALREADY_0788".to_string()]);
}

fn spawn_second_terminal(h: &mut HostHarness, beside: u64) -> u64 {
    let (_, tile) = h.app.find_pane_in_any_window(beside).unwrap();
    let context = h.app.pane_context_env_for_window(0);
    let launch = h.app.terminal_launch(
        crate::broker::pane_authority::GrantSource::OutsideProcess,
        context,
        None,
        None,
    );
    h.app
        .spawn_terminal_pane_at(
            crate::pane_ops::create::SplitPlacement {
                win_idx: 0,
                target_tile: tile,
                vertical: true,
                new_pane_first: false,
                keep_focus: true,
            },
            launch,
        )
        .expect("second terminal")
}

fn socket_request(
    h: &mut HostHarness,
    req: &HostRequest,
    ancestry: &[u32],
    token: &Path,
) -> serde_json::Value {
    let line = serde_json::to_string(req).unwrap();
    let (mut server_stream, client_stream) = std::os::unix::net::UnixStream::pair().unwrap();
    let token = token.to_string_lossy().into_owned();
    crate::rpc::register_client_stream(token.clone(), client_stream);
    crate::app::handle_socket_line(&line, &h.ipc_tx, Some(ancestry), &mut server_stream);
    drop(server_stream);
    h.run_frames(1);
    let body = crate::rpc::poll_string(&token, Some(std::time::Duration::from_secs(2))).unwrap();
    serde_json::from_str(&body).unwrap()
}

#[test]
fn agent_done_and_ask_from_one_pane_cannot_act_as_another_pane() {
    let mut h = HostHarness::new();
    let attacker = h.add_focused_terminal();
    let victim = spawn_second_terminal(&mut h, attacker);
    let attacker_pid = h.terminal_backend(attacker).child_pid();
    let root = h.workspace_root();

    let done = HostRequest::AgentDone {
        pane_id: victim,
        result: Some("{\"forged\":true}".into()),
        summary: Some("forged".into()),
        response_file: root.join("forged-done.json").to_string_lossy().into_owned(),
    };
    let reply = socket_request(
        &mut h,
        &done,
        &[attacker_pid],
        &root.join("forged-done.json"),
    );
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error_code"], "permission_denied", "{reply}");
    assert!(
        h.app
            .pane_results
            .get(&victim)
            .is_none_or(|r| r.committed.is_none()),
        "a refused agent done must not commit a result for the victim"
    );

    let ask = HostRequest::AgentAsk {
        pane_id: victim,
        question: "forged question".into(),
        response_file: root.join("forged-ask.json").to_string_lossy().into_owned(),
    };
    let reply = socket_request(&mut h, &ask, &[attacker_pid], &root.join("forged-ask.json"));
    assert_eq!(reply["error_code"], "permission_denied", "{reply}");
    assert!(
        h.app.agent_inputs().iter().all(|a| a.pane_id != victim),
        "a refused agent ask must not mark the victim blocked"
    );

    // The same peer acting as itself is accepted.
    let own = HostRequest::AgentDone {
        pane_id: attacker,
        result: Some("{\"ok\":1}".into()),
        summary: Some("mine".into()),
        response_file: root.join("own-done.json").to_string_lossy().into_owned(),
    };
    let reply = socket_request(&mut h, &own, &[attacker_pid], &root.join("own-done.json"));
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(h
        .app
        .pane_results
        .get(&attacker)
        .is_some_and(|r| r.committed.is_some()));

    // A process outside every pane reports for no pane (stint 1285).
    let outside = HostRequest::AgentDone {
        pane_id: victim,
        result: Some("{\"by\":\"human\"}".into()),
        summary: None,
        response_file: root.join("human-done.json").to_string_lossy().into_owned(),
    };
    let reply = socket_request(&mut h, &outside, &[999_999], &root.join("human-done.json"));
    assert_eq!(reply["error_code"], "permission_denied", "{reply}");
}

#[test]
fn set_agent_state_from_one_pane_cannot_change_another_pane() {
    let mut h = HostHarness::new();
    let attacker = h.add_focused_terminal();
    let victim = spawn_second_terminal(&mut h, attacker);
    let attacker_pid = h.terminal_backend(attacker).child_pid();
    let report = |pane_id| HostRequest::SetAgentState {
        pane_id,
        state: plexi_protocol::AgentState::Failed,
        agent: "claude-code".into(),
        detail: None,
        session_id: None,
        event: None,
        blocked_reason: None,
        hook: None,
    };
    for req in [report(victim), report(attacker)] {
        let line = serde_json::to_string(&req).unwrap();
        let mut ack = Vec::new();
        crate::app::handle_socket_line(&line, &h.ipc_tx, Some(&[attacker_pid]), &mut ack);
    }
    h.run_frames(2);
    let inputs = h.app.agent_inputs();
    assert!(
        inputs.iter().all(|a| a.pane_id != victim),
        "victim state was forged"
    );
    assert!(
        inputs.iter().any(|a| a.pane_id == attacker),
        "own report must land"
    );
}

#[test]
fn permissions_caller_is_derived_from_the_peer_not_the_wire() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    // A pane process is that pane's principal whatever its environment says.
    let principal = h
        .app
        .classify_socket_peer(Some(&crate::broker::caller::PeerWitness::for_live_pids(&[
            h.shell_pid(pane),
        ])))
        .principal();
    assert_eq!(
        principal,
        h.app
            .pane_principal(pane)
            .map(crate::broker::principal::Principal::Pane)
    );
    // A caller outside every pane is the shared outside principal, never the
    // human; no peer at all is nobody.
    let outside = crate::broker::caller::RequestOrigin::outside_for_test();
    assert_eq!(
        outside.socket_caller().and_then(|c| c.principal()),
        Some(crate::broker::principal::Principal::External)
    );
    assert_eq!(h.app.classify_socket_peer(None).principal(), None);
}

#[test]
fn caller_context_is_answered_from_the_verified_peer() {
    use crate::workspace::secrets::{folder_store, remove_folder_secret, set_folder_secret};

    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let pid = h.terminal_backend(pane).child_pid();
    let root = h.workspace_root();
    let ask = |h: &mut HostHarness, ancestry: &[u32], cwd: &Path, name: &str| {
        let token = root.join(name);
        let req = HostRequest::CallerContext {
            workspace_cwd: Some(cwd.to_owned()),
            response_file: token.to_string_lossy().into_owned(),
        };
        socket_request(h, &req, ancestry, &token)
    };
    let inside = ask(&mut h, &[pid], root.parent().unwrap(), "ctx-in.json");
    assert_eq!(inside["ok"], true, "{inside}");
    assert_eq!(inside["pane_id"], pane, "{inside}");
    assert!(inside["workspace_error"]
        .as_str()
        .unwrap()
        .starts_with("permission_denied"));
    assert!(
        inside["context_root"].is_string(),
        "pane has a live context root: {inside}"
    );
    let nested = root.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let before = ask(&mut h, &[pid], &nested, "ctx-before.json");
    assert_eq!(
        before.get("workspace_error"),
        Some(&serde_json::Value::Null)
    );
    set_folder_secret(folder_store(crate::broker::custody::TEST_HOST), "NESTED", &nested, "fixture").unwrap();
    let bound = ask(&mut h, &[pid], &nested, "ctx-bound.json");
    assert!(bound["workspace_error"]
        .as_str()
        .unwrap()
        .starts_with("permission_denied:"));
    remove_folder_secret(folder_store(crate::broker::custody::TEST_HOST), "NESTED", &nested).unwrap();

    let outside = ask(&mut h, &[999_999], root.parent().unwrap(), "ctx-out.json");
    assert!(outside["workspace_error"].is_null());
    assert_eq!(outside["ok"], true, "{outside}");
    assert!(
        outside["pane_id"].is_null() && outside["context_root"].is_null(),
        "{outside}"
    );
}

/// 0961 follow-up: a pane from `plexi agent spawn` carries its own routing env,
/// so `agent done` needs no manual `PLEXI_SOCKET` export, and the host accepts
/// the done from that pane's own process.
#[test]
fn agent_done_works_from_a_spawned_pane_without_a_manual_socket_export() {
    let mut h = HostHarness::new();
    let root = h.workspace_root();
    h.app.set_context_root(root.clone(), None);
    let (pane, _) = h
        .app
        .spawn_agent_worker_pane(
            "researcher",
            "pi",
            "sleep 30",
            "Audit auth",
            None,
            false,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .unwrap();
    let (pid, env) = {
        let (win, _) = h.app.find_pane_in_any_window(pane).unwrap();
        let term = h.app.windows[win]
            .panes
            .get(&pane)
            .unwrap()
            .as_terminal()
            .unwrap();
        (term.backend.child_pid(), term.spawn_env.clone())
    };
    assert_eq!(
        env.get("PLEXI_SOCKET").map(String::as_str),
        Some(crate::platform::ipc::endpoint().as_str()),
        "spawned pane must inherit the host socket"
    );
    assert_eq!(env.get("PLEXI_PANE_ID"), Some(&pane.to_string()));

    let reply_path = root.join("spawned-done.json");
    let done = HostRequest::AgentDone {
        pane_id: pane,
        result: Some("{\"answer\":42}".into()),
        summary: Some("done".into()),
        response_file: reply_path.to_string_lossy().into_owned(),
    };
    let reply = socket_request(&mut h, &done, &[pid], &reply_path);
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(h
        .app
        .pane_results
        .get(&pane)
        .is_some_and(|r| r.committed.is_some()));
}

#[test]
fn plain_panes_are_stamped_spawned_by_human_with_a_badge() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let (win, _) = h.app.find_pane_in_any_window(pane).unwrap();
    let term = h.app.windows[win]
        .panes
        .get(&pane)
        .unwrap()
        .as_terminal()
        .unwrap();
    assert_eq!(term.spawned_by.as_deref(), Some("human"));
    assert_eq!(term.spawned_by_badge().as_deref(), Some("spawned by you"));
}

/// One `permissions` socket line as the CLI sends it: no pane id, no
/// credential, stamped with `ancestry` the way the listener stamps a peer.
fn permissions_socket(
    h: &mut HostHarness,
    op: &str,
    id: Option<&str>,
    ancestry: Option<&[u32]>,
) -> serde_json::Value {
    let reply = PathBuf::from(crate::rpc::response_file("permissions-test", "json"));
    let token = reply.to_string_lossy().into_owned();
    let line = serde_json::json!({
        "type": "permissions",
        "op": op,
        "id": id,
        "response_file": token,
    })
    .to_string();
    let (mut server_stream, client_stream) = std::os::unix::net::UnixStream::pair().unwrap();
    crate::rpc::register_client_stream(token.clone(), client_stream);
    crate::app::handle_socket_line(&line, &h.ipc_tx, ancestry, &mut server_stream);
    drop(server_stream);
    h.run_frames(1);
    let body = crate::rpc::poll_string(&token, Some(std::time::Duration::from_secs(2))).unwrap();
    serde_json::from_str(&body).unwrap()
}

/// Stint 1271: a socket caller whose ancestry reaches no pane of this host
/// (detached from its pane, another channel's pane, launchd) and carries no
/// credential is not human. Its `allow` and `reset` file Needs you and change
/// nothing; only a desktop click applies them.
#[test]
fn socket_caller_with_no_pane_is_not_human() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let pid = h.terminal_backend(term).child_pid();
    let root = h.workspace_root();
    write_workspace(&root, "ws-1271", &[]);
    let get = serde_json::json!({"type":"secret_get","name":"API_KEY_1271","workspace_root":root});
    let peer = crate::broker::caller::PeerWitness::for_live_pids(&[pid]);
    let (client, ask) = live_secret(&mut h, get, &peer);
    let pending = ask.pending_request_id;

    // With no peer capture at all, nothing is filed for nobody.
    let unidentified = permissions_socket(&mut h, "allow", Some(&pending), None);
    assert_eq!(unidentified["error_code"], "permission_denied", "{unidentified}");
    // Outside every pane: a request, never an approval.
    let detached: [Option<&[u32]>; 1] = [Some(&[999_999])];
    for ancestry in detached {
        let reply = permissions_socket(&mut h, "allow", Some(&pending), ancestry);
        assert_eq!(reply["status"], "needs_you", "{ancestry:?}: {reply}");
        assert_eq!(reply["ok"], false, "{reply}");
        assert!(
            monitor().host_records().pending_id(&pending).is_some(),
            "{ancestry:?}: the pending ask was approved without a click"
        );
    }

    monitor()
        .approve_pending(&pending, ApprovalChoice::DenyAlways)
        .unwrap();
    assert_eq!(read_client(client, "pane get denied")["reason"], "denied");
    let deny = monitor()
        .host_records()
        .entries()
        .into_iter()
        .find(|entry| entry.kind == "deny")
        .expect("stored denial")
        .id;
    for op in ["reset", "allow"] {
        for ancestry in detached {
            let reply = permissions_socket(&mut h, op, Some(&deny), ancestry);
            assert_eq!(reply["status"], "needs_you", "{op} {ancestry:?}: {reply}");
            assert!(
                monitor()
                    .host_records()
                    .entries()
                    .iter()
                    .any(|e| e.id == deny),
                "{op} {ancestry:?}: the denial changed without a click"
            );
        }
    }
    let listed = permissions_socket(&mut h, "list", None, Some(&[999_999]));
    assert_eq!(listed["ok"], true, "{listed}");

    // The filed item is applied by a desktop click, never by the socket.
    let filed = permissions_socket(&mut h, "reset", Some(&deny), Some(&[999_999]));
    let item = filed["needs_you_id"].as_str().unwrap().to_string();
    assert!(monitor()
        .resolve_needs_you_from(&item, true, crate::broker::gate::ResolveSurface::Socket)
        .is_err());
    assert!(monitor()
        .host_records()
        .entries()
        .iter()
        .any(|e| e.id == deny));
    monitor()
        .resolve_needs_you_from(&item, true, crate::broker::gate::ResolveSurface::Desktop)
        .unwrap();
    assert!(
        monitor()
            .host_records()
            .entries()
            .iter()
            .all(|e| e.id != deny),
        "the desktop click applies the reset"
    );
}

/// An older CLI still sends the removed `pane_id`/`credential` fields. The host
/// answers with the parse error instead of leaving the caller to time out.
#[test]
fn permissions_request_with_removed_fields_gets_a_clear_error() {
    let mut h = HostHarness::new();
    let reply = PathBuf::from(crate::rpc::response_file("permissions-old", "json"));
    let token = reply.to_string_lossy().into_owned();
    let line = serde_json::json!({
        "type": "permissions",
        "op": "allow",
        "id": "grant-x",
        "pane_id": null,
        "credential": null,
        "response_file": token,
    })
    .to_string();
    let (mut server_stream, client_stream) = std::os::unix::net::UnixStream::pair().unwrap();
    crate::rpc::register_client_stream(token.clone(), client_stream);
    crate::app::handle_socket_line(&line, &h.ipc_tx, Some(&[999_999]), &mut server_stream);
    drop(server_stream);
    h.run_frames(1);
    let body = crate::rpc::poll_string(&token, Some(std::time::Duration::from_secs(2))).unwrap();
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error_code"], "invalid_request", "{value}");
    assert!(
        value["error"]
            .as_str()
            .unwrap_or("")
            .contains("unknown field"),
        "{value}"
    );
    assert_eq!(
        value["host"]["version_text"],
        crate::distribution::version_text(),
        "the refusal names the host build: {value}"
    );
}

/// A verb answered with the writer's own bytes reads a refusal only from the
/// error frame: parse, removed field and duplicate label refusals.
#[cfg(unix)]
#[test]
fn raw_bytes_verbs_get_framed_refusals() {
    use crate::rpc::{poll_slot_reply, SlotReply};
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let requests = [
        serde_json::json!({"type":"slot_read","pane_id":pane,"slot_name":"s"}),
        serde_json::json!({"type":"slot_wait","pane_id":pane,"slot_name":"s","pattern":"x","timeout_secs":1.0}),
        serde_json::json!({"type":"pane_message_recv","pane_id":pane,"wait":false,"timeout_secs":1.0}),
        serde_json::json!({"type":"pane_result_read","pane_id":pane,"wait":false,"timeout_secs":1.0}),
    ];
    for request in requests {
        for (extra, code) in [
            ("an_unknown_field", "invalid_request"),
            ("source_pane_id", "removed_field"),
            ("", "duplicate_reply_registration"),
        ] {
            let token = crate::rpc::response_file("framed-refusal", "json");
            let mut request = request.clone();
            request["response_file"] = serde_json::json!(token);
            if !extra.is_empty() {
                request[extra] = serde_json::json!(1);
            }
            let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            crate::rpc::register_client_stream(token.clone(), client);
            // Holds the label the third case asks for a second time.
            let (held, _held_client) = std::os::unix::net::UnixStream::pair().unwrap();
            if extra.is_empty() {
                assert!(crate::rpc::ReplyRegistry::register(token.clone(), held));
            }
            crate::app::handle_socket_line(&request.to_string(), &h.ipc_tx, Some(&[999_999]), &mut server);
            drop(server);
            h.run_frames(1);
            let reply = poll_slot_reply(&token, Some(std::time::Duration::from_secs(2)));
            let Ok(SlotReply::Err(body)) = reply else {
                panic!("{code} for {request} was not framed");
            };
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error_code"], code, "{body}");
        }
    }
}

/// Stint 1272: a raw `set_permission` socket line, from a pane process or from
/// a process with no pane, writes no grant anywhere and is told what replaced it.
#[test]
fn raw_set_permission_socket_line_writes_no_grant() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let pane_pid = h.terminal_backend(pane).child_pid();
    let root = h.workspace_root();
    let profile = h.app.permission_store_dir.clone();
    // The deleted handler wrote the monitor for `permission_store_dir`.
    let broker = || PermissionMonitor::for_profile(&profile).unwrap();
    let grants_before = broker().grant_store().records().to_vec();
    let callers: [Option<&[u32]>; 3] = [Some(&[pane_pid]), Some(&[]), None];
    let mut acks = Vec::new();
    for (i, ancestry) in callers.into_iter().enumerate() {
        let reply = crate::testing::reply::expect(&format!("set-permission-{i}"));
        let line = serde_json::json!({
            "type": "set_permission",
            "plugin_id": "chess",
            "workspace": root.to_string_lossy(),
            "capability": "permissions.manage",
            "state": "green",
            "response_file": reply,
        })
        .to_string();
        let mut ack = Vec::new();
        crate::app::handle_socket_line(&line, &h.ipc_tx, ancestry, &mut ack);
        h.run_frames(2);
        assert!(
            !crate::testing::reply::answered(&reply),
            "caller {i}: the set handler ran and replied"
        );
        acks.push(ack);
    }
    let stored = crate::app::permissions::PermissionStore::load_or_default(&profile).unwrap();
    assert_eq!(
        stored.iter_entries().count(),
        0,
        "permissions.toml was written"
    );
    assert_eq!(
        broker().grant_store().records(),
        grants_before.as_slice(),
        "broker grant store changed"
    );
    for (i, ack) in acks.iter().enumerate() {
        let ack: serde_json::Value = serde_json::from_slice(ack)
            .unwrap_or_else(|e| panic!("caller {i} got no JSON refusal: {e}"));
        assert_eq!(ack["error_code"], "request_removed", "{ack}");
        assert!(
            ack["error"]
                .as_str()
                .unwrap_or("")
                .contains("plexi permissions"),
            "refusal must name the replacement: {ack}"
        );
    }
}

/// Stint 1666: a routine saved while routines still received secrets (a
/// `HostSystem` grant recording secret eligibility, as alpha saved it)
/// restores without them. A desktop terminal saved beside it in the same
/// directory is the control and still receives its workspace-injected and
/// its folder secret after the restart.
#[test]
fn restored_routine_grant_drops_its_saved_secret_eligibility() {
    use crate::broker::pane_authority::{Provenance, SavedPaneAuthority, SecretEligibility};
    use std::collections::HashMap;
    let _features =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::FolderSecrets]);
    let profile = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = crate::platform::path::canonical_or_self(tmp.path());
    let (injected, injected_value) = ("API_KEY_1666", "workspace-1666-canary");
    let (folder, folder_value) = ("PLEXI_FOLDER_1666_RESTORE", "folder-1666-canary");
    let (desktop, routine) = {
        let mut h = HostHarness::from_profile_dir(profile.path());
        write_workspace(&root, "ws-1666", &[injected]);
        crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
            .set(&format!("plexi:ws-1666:{injected}"), injected_value)
            .unwrap();
        crate::workspace::secrets::set_folder_secret(
            crate::workspace::secrets::folder_store(crate::broker::custody::TEST_HOST),
            folder,
            &root,
            folder_value,
        )
        .unwrap();
        let view = h.add_test_pane();
        h.focus_pane(view);
        h.app.set_context_root(root.clone(), None);
        let tile = h.app.windows[0].tree.tiles.find_pane(&view).unwrap();
        let context = h.app.pane_context_env_for_window(0);
        let launch = h
            .app
            .desktop_terminal_launch(context, Some(root.clone()), None);
        let desktop = h
            .app
            .spawn_terminal_pane_at(
                crate::pane_ops::create::SplitPlacement {
                    win_idx: 0,
                    target_tile: tile,
                    vertical: true,
                    new_pane_first: false,
                    keep_focus: true,
                },
                launch,
            )
            .expect("desktop terminal");
        let routine = h
            .app
            .fire_routine("restore-1666", "sleep 30", "", false, &root)
            .expect("routine pane");
        assert!(h.app.save_workspace_now(), "saved");
        (desktop, routine)
    };
    // As alpha saved the routine: secret-eligible, bound to its directory.
    let mut ws = crate::workspace::WorkspaceFile::load_from(profile.path()).expect("saved");
    let pane = ws
        .windows
        .iter_mut()
        .flat_map(|w| w.panes.iter_mut())
        .find(|p| p.id == routine)
        .expect("routine saved");
    let mut saved: SavedPaneAuthority =
        serde_json::from_value(pane.authority.clone().expect("routine grant saved")).unwrap();
    assert_eq!(saved.grant.provenance, Provenance::HostSystem);
    saved.grant.secrets = SecretEligibility {
        workspace_terminal_env: true,
        workspace_root: None,
        folder: true,
        directory: Some(root.clone()),
    };
    pane.authority = Some(serde_json::to_value(&saved).unwrap());
    ws.save_to(profile.path()).expect("rewrite save");

    let envs = std::rc::Rc::new(std::cell::RefCell::new(HashMap::<
        u64,
        HashMap<String, String>,
    >::new()));
    let record = envs.clone();
    let _entry = crate::pane_ops::construct::probes::on_backend_entry(move |settings| {
        if let Some(id) = settings
            .env
            .get("PLEXI_PANE_ID")
            .and_then(|id| id.parse().ok())
        {
            record.borrow_mut().insert(id, settings.env.clone());
        }
        Ok(())
    });
    let h = HostHarness::from_profile_dir(profile.path());
    let envs = envs.borrow();
    let control = envs.get(&desktop).expect("desktop control restored");
    assert_eq!(
        control.get(injected).map(String::as_str),
        Some(injected_value),
        "control: workspace-injected secret"
    );
    assert_eq!(
        control.get(folder).map(String::as_str),
        Some(folder_value),
        "control: folder secret"
    );
    let restored = envs.get(&routine).expect("routine restored");
    assert!(
        !restored.contains_key(injected),
        "routine: workspace-injected secret arrived"
    );
    assert!(
        !restored.contains_key(folder),
        "routine: folder secret arrived"
    );
    let grant = h
        .app
        .pane_authority(routine)
        .expect("grant")
        .grant()
        .clone();
    assert_eq!(grant.provenance, Provenance::HostSystem);
    assert_eq!(grant.secrets, SecretEligibility::none());
}
