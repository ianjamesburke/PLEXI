//! Stint 1285: one typed caller at the socket boundary. Each test drives a
//! real socket line through the admission entry with a kernel-shaped
//! witness, and pins one former "is this the human" decision.

use crate::broker::caller::{AncestryEnd, PeerHop, PeerWitness, SocketCaller};
#[cfg(test)]
use crate::broker::gate::TestGrantSeed;
use crate::testing::HostHarness;

/// A witness whose nearest process is `pid` (a live process), ending how
/// `end` says.
fn witness(pid: u32, end: AncestryEnd) -> PeerWitness {
    let mut peer = PeerWitness::for_live_pids(&[pid]);
    peer.end = end;
    peer
}

/// A witness for a process outside every pane: this test process, whose
/// lineage the kernel walks to the root.
fn outside() -> PeerWitness {
    let peer = PeerWitness::capture(std::process::id());
    assert_eq!(peer.end, AncestryEnd::ReachedRoot, "{peer:?}");
    peer
}

/// Read the client half of a reply connection to its end, as the CLI does:
/// the host's ack byte is dropped and the JSON body returned. There is no
/// file fallback on this path, so a reply that took one is never seen.
pub(crate) fn read_client(
    mut client: std::os::unix::net::UnixStream,
    line: &str,
) -> serde_json::Value {
    use std::io::Read as _;
    // macOS refuses a timeout (EINVAL) once the host half is closed; the
    // read then ends at once anyway.
    let _ = client.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    let mut bytes = Vec::new();
    client
        .read_to_end(&mut bytes)
        .unwrap_or_else(|error| panic!("no reply on the connection to {line}: {error}"));
    let body = String::from_utf8_lossy(&bytes);
    let body = body.trim_start_matches('\u{6}').trim();
    assert!(!body.is_empty(), "no reply on the connection to {line}");
    serde_json::from_str(body).unwrap_or_else(|_| serde_json::json!({ "raw": body }))
}

/// Send one request line as the socket listener would, from `peer`, and
/// return the reply read from the client's end of that connection.
pub(crate) fn send(
    h: &mut HostHarness,
    mut request: serde_json::Value,
    peer: Option<PeerWitness>,
) -> serde_json::Value {
    let token = crate::rpc::response_file("socket-policy-test", "json");
    request["response_file"] = serde_json::json!(token);
    let line = request.to_string();
    let client = open_request(h, &line, peer.as_ref());
    h.run_frames(2);
    let reply = read_client(client, &line);
    assert!(
        !std::path::Path::new(&token).exists(),
        "the reply took the file fallback: {line}"
    );
    reply
}

pub(crate) fn open_request(
    h: &HostHarness,
    line: &str,
    peer: Option<&PeerWitness>,
) -> std::os::unix::net::UnixStream {
    let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
    crate::app::handle_socket_line_in(h.profile_dir(), line, &h.ipc_tx, peer, &mut server);
    client
}

fn pane_witness(h: &HostHarness, pane: u64) -> PeerWitness {
    PeerWitness::for_live_pids(&[h.shell_pid(pane)])
}

#[test]
fn revoked_lifecycle_follows_give_the_same_first_reply_for_own_and_foreign_panes() {
    use crate::app::ui_mailbox::{EguiWake, UiMailbox};
    use crate::broker::{ActorScope, GrantDuration, GrantRecord, GrantSource, ResourceScope};
    use crate::host::event_subscriptions::HostSubscribeReply;
    use crate::host::pane_lifecycle::{PUBLISHER, STREAM};
    use crate::host::plugin_timeline;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    let mut h = HostHarness::new();
    let own = h.add_focused_terminal();
    let foreign = crate::testing::reserve_pane_id_block();
    let context = h.app.windows[h.app.active_window].context_id;
    let foreign_context = crate::testing::reserve_test_context_id();
    let timeline = plugin_timeline::global();
    timeline
        .lock()
        .unwrap()
        .locate_lifecycle_pane(foreign, foreign_context);
    let peer = pane_witness(&h, own);
    let principal = h
        .app
        .classify_socket_peer(Some(&peer))
        .principal()
        .unwrap();
    let workspace = h.app.context_authority_root(context).unwrap();
    let monitor = Arc::clone(h.app.host_subscriptions.monitor());
    let timeout = crate::testing::load_aware_timeout(Duration::from_secs(3));

    let mut follow_after_revoke = |target: u64| {
        let mut grant = GrantRecord::event_stream_allow(
            &principal,
            ActorScope::User,
            &format!("{PUBLISHER}::{STREAM}"),
            &workspace,
            GrantDuration::Session,
            GrantSource::Session,
            Some(monitor.session_id().to_owned()),
        );
        grant.resource_scope = ResourceScope::Pane;
        grant.resource_id = Some(target.to_string());
        let grant_id = grant.grant_id.clone();
        monitor.seed_grants_for_test([grant], TestGrantSeed::Live);

        let wake = Arc::new(EguiWake::new(h.app.ctx.clone()));
        let (subscribe, requests) = UiMailbox::channel(wake.clone(), "follow-revoke-test");
        let (publish, _publications) = UiMailbox::channel(wake, "follow-revoke-test-publish");
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(timeout)).unwrap();
        let ipc = h.ipc_tx.clone();
        let peer = peer.clone();
        let profile = h.profile_dir().to_owned();
        let worker = std::thread::spawn(move || {
            crate::app::handle_socket_connection(&profile, server, ipc, subscribe, publish, Some(peer))
        });
        let frame = serde_json::json!({"type":"pane_lifecycle_follow", "pane_id":target});
        writeln!(client, "{frame}").unwrap();

        let deadline = Instant::now() + timeout;
        let mut request = loop {
            match requests.try_recv() {
                Ok(request) => break request,
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "follow request did not arrive");
                    h.hidden_frame();
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("follow request: {error}"),
            }
        };
        // Hold the transport reply until the registered permit has gone stale.
        let (registered, registration) = mpsc::sync_channel(1);
        let reply = std::mem::replace(&mut request.reply, registered);
        h.app.admit_subscribe_request(request);
        let admitted = registration.recv_timeout(timeout).unwrap();
        if let HostSubscribeReply::Err { message } = &admitted {
            panic!("follow did not register before revocation: {message}");
        }
        assert!(monitor.revoke_grant_id(&grant_id).unwrap());
        reply.send(admitted).unwrap();

        let mut client = BufReader::new(client);
        let mut bytes = Vec::new();
        client.read_until(b'\n', &mut bytes).unwrap();
        let frame: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // A refusal must close the stream. An erroneous acknowledgement
        // leaves it open, so disconnect after capturing that first frame.
        if frame["type"] == "error" {
            client.read_to_end(&mut bytes).unwrap();
        }
        drop(client);
        worker.join().unwrap();
        String::from_utf8(bytes).unwrap()
    };
    let own_reply = follow_after_revoke(own);
    let foreign_reply = follow_after_revoke(foreign);
    timeline.lock().unwrap().close_lifecycle_pane(foreign);
    assert_eq!(own_reply, foreign_reply);
    assert_eq!(
        own_reply,
        "{\"message\":\"Event delivery is no longer allowed.\",\"type\":\"error\"}\n"
    );
}

#[test]
fn a_terminal_shell_is_a_pane_caller_only_at_its_own_incarnation() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let pid = h.shell_pid(pane);
    let caller = h.app.classify_socket_peer(Some(&pane_witness(&h, pane)));
    let SocketCaller::Pane(found) = caller else {
        panic!("expected a pane caller, got {caller:?}");
    };
    assert_eq!(found.terminal_pane, pane);
    // The same pid at another start time is a reused pid, not this pane.
    let mut reused = pane_witness(&h, pane);
    reused.hops[0] = PeerHop {
        pid,
        start: crate::platform::process::process_info(std::process::id())
            .unwrap()
            .start,
    };
    reused.end = AncestryEnd::LookupFailed;
    assert!(matches!(
        h.app.classify_socket_peer(Some(&reused)),
        SocketCaller::Unidentified(_)
    ));
}

#[test]
fn an_outside_process_is_external_and_an_incomplete_walk_is_unidentified() {
    let h = HostHarness::new();
    assert!(matches!(
        h.app.classify_socket_peer(Some(&outside())),
        SocketCaller::External(_)
    ));
    assert!(matches!(
        h.app
            .classify_socket_peer(Some(&witness(std::process::id(), AncestryEnd::LookupFailed))),
        SocketCaller::Unidentified(_)
    ));
    assert!(matches!(
        h.app.classify_socket_peer(None),
        SocketCaller::Unidentified(_)
    ));
}

/// Inventory 15: an own-pane report from another pane, from outside, or
/// from nobody is refused (round3 6b).
#[test]
fn agent_reports_only_for_the_callers_own_pane() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = h.add_focused_terminal();
    let done = |pane: u64| {
        serde_json::json!({"type": "agent_done", "pane_id": pane, "result": "{}", "summary": "s"})
    };
    let peer = pane_witness(&h, caller);
    let from_other = send(&mut h, done(target), Some(peer));
    assert_eq!(from_other["error_code"], "permission_denied", "{from_other}");
    let from_outside = send(&mut h, done(target), Some(outside()));
    assert_eq!(from_outside["error_code"], "permission_denied", "{from_outside}");
    let from_nobody = send(&mut h, done(target), None);
    assert_eq!(from_nobody["error_code"], "permission_denied", "{from_nobody}");
}

/// Inventory 12: a socket answer never answers; the question stays pending
/// and the asker never holds a token that would.
#[test]
fn a_socket_caller_cannot_answer_a_question() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let asked = send(
        &mut h,
        serde_json::json!({"type": "needs_you_api", "op": "ask", "payload": {"question": "ship?"}}),
        Some(peer),
    );
    assert_eq!(asked["ok"], true, "{asked}");
    assert!(asked["ui_token"].is_null(), "a socket asker got a token: {asked}");
    let id = asked["id"].as_str().unwrap().to_string();
    let own = pane_witness(&h, pane);
    for peer in [Some(own), Some(outside()), None] {
        let answered = send(
            &mut h,
            serde_json::json!({"type": "needs_you_api", "op": "answer",
                "payload": {"id": id, "answer": "yes"}}),
            peer,
        );
        assert_eq!(answered["error_code"], "approval_required", "{answered}");
    }
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    assert!(monitor
        .host_records()
        .question(&id)
        .is_some_and(|item| item.answer.is_none()));
}

/// Inventory 23: the asker is the classified caller, never a payload actor.
#[test]
fn a_question_is_asked_as_the_caller_not_the_payload_actor() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let asked = send(
        &mut h,
        serde_json::json!({"type": "needs_you_api", "op": "ask",
            "payload": {"question": "q", "actor": "user", "pane_id": 999, "context_id": 999}}),
        Some(peer),
    );
    assert_eq!(asked["item"]["actor"], format!("pane:{pane}"), "{asked}");
}

#[test]
fn reused_pane_number_socket_questions_and_permission_observations_are_private() {
    use serde_json::{json, Value};
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let monitor = crate::broker::gate::PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let peer = pane_witness(&h, pane);
    let api = |h: &mut HostHarness, op: &str, payload: Value| {
        send(
            h,
            json!({"type":"needs_you_api","op":op,"payload":payload}),
            Some(peer.clone()),
        )
    };
    let ask = json!({"question":"Review?", "session_id":"same-session","run_tag":"same-op","correlation_id":"same-op"});
    let write = json!({"type":"assistant_host_tool","name":"host.files.write",
        "input_json":json!({"path":h.workspace_root().join("probe"),"content":"same"}).to_string()});
    let permission = |h: &mut HostHarness| {
        send(
            h,
            json!({"type":"list_permission_requests"}),
            Some(peer.clone()),
        )
    };
    let first = api(&mut h, "ask", ask.clone())["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(api(&mut h, "ask", ask.clone())["id"], first);
    let _ = send(&mut h, write.clone(), Some(peer.clone()));
    let first_pending = monitor
        .host_records()
        .pending()
        .into_iter()
        .find(|row| row.tool == "host.files.write")
        .unwrap()
        .pending_request_id;
    assert!(permission(&mut h).to_string().contains(&first_pending));
    let first_question = monitor.host_records().question(&first).unwrap();
    let first_run = monitor.host_records().run(&first).unwrap();
    let first_audit = monitor
        .records_for(&crate::broker::principal::Principal::Pane(
            h.app.pane_principal(pane).unwrap(),
        ))
        .audit();
    assert!(!first_audit.is_empty());
    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap();
    terminal.replace_grant_for_test(terminal.authority().unwrap().grant().clone());
    for op in ["show", "reconcile", "complete"] {
        let foreign = api(&mut h, op, json!({"id":first}));
        let missing = api(&mut h, op, json!({"id":"missing-id"}));
        assert_eq!(
            foreign.to_string().replace(&first, "missing-id"),
            missing.to_string(),
            "{op}"
        );
    }

    for id in [&first, &first_pending] {
        let resolve = |h: &mut HostHarness, id: &str| {
            send(
                h,
                json!({"type":"resolve_needs_you","id":id,"approve":false}),
                Some(peer.clone()),
            )
        };
        assert_eq!(
            resolve(&mut h, id).to_string().replace(id, "missing-id"),
            resolve(&mut h, "missing-id").to_string()
        );
    }
    let second = api(&mut h, "ask", ask)["id"].as_str().unwrap().to_owned();
    assert_ne!(first, second);
    let listed = send(&mut h, json!({"type":"list_needs_you"}), Some(peer.clone()));
    assert!(listed.to_string().contains(&second), "{listed}");
    assert!(!listed.to_string().contains(&first), "{listed}");
    assert_eq!(
        api(&mut h, "show", json!({"id":"same-op"}))["continuation"]["needs_you_id"],
        second
    );
    assert_eq!(
        api(&mut h, "complete", json!({"id":"same-op","receipt":"B"}))["ok"],
        true
    );
    let _ = send(&mut h, write, Some(peer.clone()));
    let seen = permission(&mut h);
    assert_eq!(seen["pending"].as_array().unwrap().len(), 1, "{seen}");
    assert!(!seen.to_string().contains(&first_pending), "{seen}");
    let own = monitor.records_for(&crate::broker::principal::Principal::Pane(
        h.app.pane_principal(pane).unwrap(),
    ));
    assert_eq!(seen["audit"], serde_json::to_value(own.audit()).unwrap());
    assert!(!own.audit().is_empty());
    for fact in first_audit {
        assert!(monitor
            .host_records()
            .audit()
            .iter()
            .any(|row| row.actor == first_question.actor && row.call_id == fact.call_id));
        assert!(!seen["audit"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["call_id"] == fact.call_id));
    }
    let done = send(
        &mut h,
        json!({"type":"agent_done","pane_id":pane,"summary":"done"}),
        Some(peer),
    );
    assert_eq!(done["ok"], true, "{done}");
    assert!(monitor
        .host_records()
        .question(&second)
        .unwrap()
        .resolution
        .is_some());
    assert_eq!(
        monitor.host_records().question(&first).unwrap(),
        first_question
    );
    assert_eq!(monitor.host_records().run(&first).unwrap(), first_run);
    assert!(monitor.host_records().pending_id(&first_pending).is_none());
    assert_eq!(
        monitor.host_records().question(&first_pending).unwrap().resolution,
        Some(crate::broker::gate::NeedsYouResolution::Retired),
    );
}

#[test]
fn reused_pane_number_send_requires_a_new_approval_and_ignores_a_late_submit() {
    use crate::broker::gate::{ApprovalChoice, ContinuationState, PermissionMonitor};
    use serde_json::json;
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = h.add_focused_terminal();
    h.terminal_backend(target).enable_input_tap();
    let peer = pane_witness(&h, caller);
    let mon = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let dispatch = |h: &mut HostHarness, id: &str, submit: bool| {
        let response = crate::rpc::response_file_in(h.profile_dir(), "send-reuse", "json");
        let line = json!({"type":"send_to_pane","pane_id":target,
            "text":"same","submit":submit,"operation_id":id,"response_file":response})
        .to_string();
        let client = open_request(h, &line, Some(&peer));
        h.hidden_frame();
        client
    };
    let first = dispatch(&mut h, "same-op", false);
    let approval = h.app.pending_send_approvals[0].pending_request_id.clone();
    mon.approve_pending(&approval, ApprovalChoice::Session)
        .unwrap();
    h.hidden_frame();
    let reply = read_client(first, "first send");
    assert_eq!(reply["ok"], true, "{reply}");
    let delivered = mon.host_records().run(&approval).unwrap();
    assert_eq!(delivered.state, ContinuationState::Completed);
    assert_eq!(h.terminal_backend(target).take_input_tap(), b"same");
    let late = dispatch(&mut h, "late-submit", true);
    if let Some(wait) = h.app.pending_send_approvals.first() {
        mon.approve_pending(&wait.pending_request_id, ApprovalChoice::Once)
            .unwrap();
        h.hidden_frame();
    }
    assert_eq!(h.terminal_backend(target).take_input_tap(), b"same");
    let unknown = mon.host_records().run("late-submit").unwrap();
    let terminal = h.app.windows[0]
        .panes
        .get_mut(&caller)
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap();
    terminal.replace_grant_for_test(terminal.authority().unwrap().grant().clone());
    h.hidden_frame();
    let reply = read_client(late, "delayed submit after the sender was replaced");
    assert_eq!(reply["error_code"], "outcome_unknown");
    assert!(h.terminal_backend(target).take_input_tap().is_empty());
    assert_eq!(mon.host_records().run(&unknown.run_id).unwrap(), unknown);
    let second = dispatch(&mut h, "same-op", false);
    assert!(h.terminal_backend(target).take_input_tap().is_empty());
    let next = h.app.pending_send_approvals[0].pending_request_id.clone();
    assert_ne!(next, approval);
    assert_eq!(
        mon.host_records().run(&next).unwrap().request_fingerprint,
        delivered.request_fingerprint
    );
    mon.approve_pending(&next, ApprovalChoice::Deny).unwrap();
    h.hidden_frame();
    let reply = read_client(second, "replacement send");
    assert_eq!(reply["error_code"], "permission_denied", "{reply}");
    assert_eq!(
        mon.host_records().run(&next).unwrap().state,
        ContinuationState::Canceled
    );
    assert_eq!(mon.host_records().run(&approval).unwrap(), delivered);
    assert!(h.terminal_backend(target).take_input_tap().is_empty());
}

/// Inventory 6 and 19: no caller gets "operator" or "*" authority; widening
/// beyond what the caller holds files a request and writes no grant.
#[test]
fn create_agent_beyond_the_callers_grants_files_a_request() {
    let _mesh = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let workspace = h.workspace_root();
    let create = |name: &str| {
        serde_json::json!({"type": "agents_api", "op": "create_agent", "payload": {
            "workspace": workspace, "name": name, "grants": ["agents.ping=allow"]}})
    };
    let own = pane_witness(&h, pane);
    for (name, peer) in [
        ("from-desktop-pane", Some(own)),
        ("from-outside", Some(outside())),
    ] {
        let reply = send(&mut h, create(name), peer);
        assert_eq!(reply["ok"], false, "{name}: {reply}");
        assert!(reply["needs_you_id"].is_string(), "{name}: {reply}");
    }
    let unidentified = send(&mut h, create("from-nobody"), None);
    assert_eq!(unidentified["error_code"], "permission_denied", "{unidentified}");
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    assert!(
        !monitor
            .grant_store()
            .records()
            .iter()
            .any(|row| row.actor.id().starts_with("agent:from-")),
        "a refused create wrote a grant"
    );
}

/// P1-7: a team run names no caller in its payload; a claim is refused by name.
#[test]
fn a_team_run_claiming_a_caller_pane_is_refused_by_name() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let workspace = h.workspace_root();
    let reply = send(
        &mut h,
        serde_json::json!({"type": "agents_api", "op": "team_run", "payload": {
            "workspace": workspace, "name": "t", "question": "q",
            "caller_pane": pane}}),
        Some(outside()),
    );
    assert_eq!(reply["error_code"], "removed_field", "{reply}");
    assert_eq!(reply["field"], "caller_pane", "{reply}");
    assert!(h.app.team_runs.is_empty(), "nothing started");
}

/// Stint 1745: `pane new --agent` from outside every pane is admitted and its
/// reply is parked on the boot, so the CLI has no refusal of its own to add.
#[test]
fn an_outside_process_may_open_an_agent_pane() {
    let mut h = HostHarness::new();
    h.add_test_pane();
    HostHarness::write_agent_entry(&h.workspace_root(), "sleeper", "sleep 30");
    let token = crate::rpc::response_file("socket-policy-test", "json");
    let request = serde_json::json!({"type": "spawn_pane", "type_id": "terminal", "args": [],
        "agent": "sleeper", "boot_timeout_secs": 60.0, "response_file": token});
    let _client = open_request(&h, &request.to_string(), Some(&outside()));
    h.run_frames(2);
    let parked: Vec<_> = h
        .app
        .pending_agent_boots
        .iter()
        .map(|boot| boot.agent_cmd.as_str())
        .collect();
    assert_eq!(parked, ["sleep 30"]);
}

/// Inventory 8: an outside process types into a pane as itself, like
/// `pane new` (ruling 192); a pane the person opened is brokered like any
/// pane; a caller with no identity sends nothing.
#[test]
fn pane_send_from_outside_reaches_the_pane_and_from_a_pane_needs_the_broker() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = h.add_focused_terminal();
    h.terminal_backend(target).enable_input_tap();
    let send_to = serde_json::json!({"type": "send_to_pane", "pane_id": target, "text": "echo hi",
        "submit": false, "paste": false, "operation_id": "pane-send-outside",
        "generated_operation_id": true});
    let nobody_reply = send(&mut h, send_to.clone(), None);
    assert_eq!(nobody_reply["error_code"], "permission_denied", "{nobody_reply}");
    assert!(
        !h.terminal_backend(target).take_input_tap().ends_with(b"echo hi"),
        "an unidentified caller typed into the target"
    );
    let outside_reply = send(&mut h, send_to.clone(), Some(outside()));
    assert_eq!(outside_reply["ok"], true, "{outside_reply}");
    assert!(
        h.terminal_backend(target).take_input_tap().ends_with(b"echo hi"),
        "an outside pane send must reach the target"
    );
    assert!(
        h.app.pending_send_approvals.is_empty(),
        "an outside pane send is attributed, not brokered"
    );
    // From the person's own pane: the broker asks; nothing is typed until a
    // desktop click approves.
    let mut request: plexi_protocol::HostRequest = serde_json::from_value(send_to).unwrap();
    if let plexi_protocol::HostRequest::SendToPane { response_file, .. } = &mut request {
        *response_file = Some(crate::rpc::response_file("socket-policy-send", "json"));
    }
    h.inject_from_pane(caller, request);
    h.run_frames(2);
    assert!(
        h.app.pending_send_approvals.iter().any(|item| item.pane_id == target),
        "a pane send from a desktop pane must wait for approval"
    );
    assert!(
        !h.terminal_backend(target).take_input_tap().ends_with(b"echo hi"),
        "the text reached the target without admission"
    );
}

/// Inventory 22: the event bus ignores a claimed pane.
#[test]
fn event_bus_caller_is_never_the_claimed_pane() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    assert_eq!(h.app.resolve_event_bus_caller(None), (None, None, None));
    let caller = h.app.classify_socket_peer(Some(&pane_witness(&h, pane)));
    assert_eq!(h.app.resolve_event_bus_caller(Some(&caller)).0, Some(pane));
    let _ = &mut h;
}

/// Inventory 9 and 10: the person's own pane gets no secret inventory
/// shortcut.
#[test]
fn secret_list_admits_every_pane_as_itself() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let context = h.app.windows[h.app.active_window].context_id;
    let peer = pane_witness(&h, pane);
    let reply = send(
        &mut h,
        serde_json::json!({"type": "pane_secret_list", "context": context.to_string()}),
        Some(peer),
    );
    assert_eq!(reply["error_code"], "permission_denied", "{reply}");
}

/// Stream frames outside `HostRequest` pass the same entry.
#[test]
fn stream_frames_are_admitted_on_the_host_thread() {
    let mut h = HostHarness::new();
    let (reply, admitted) = std::sync::mpsc::sync_channel(1);
    h.ipc_tx
        .send(crate::app::socket_caller::PaneIpcMessage::Admit {
            peer: None,
            frame: crate::app::socket_policy::StreamFrame::EventsSubscribe,
            scope: None,
            reply,
        })
        .unwrap();
    h.run_frames(1);
    let refusal = admitted.recv().unwrap().unwrap_err();
    assert_eq!(refusal.code, "permission_denied");
}

/// A delegated row is never the person's, and an outside-process row lasts
/// at most the session, on write and on lookup.
#[test]
fn outside_process_grants_are_once_or_session_only() {
    use crate::broker::GrantDuration;
    for duration in [
        GrantDuration::Once,
        GrantDuration::Session,
        GrantDuration::Workspace,
        GrantDuration::Document,
        GrantDuration::Game,
        GrantDuration::Path,
        GrantDuration::PackageIdentity,
        GrantDuration::Always,
    ] {
        assert_eq!(
            duration.allowed_for_external(),
            matches!(duration, GrantDuration::Once | GrantDuration::Session),
            "{duration:?}"
        );
    }
    let principal = crate::broker::principal::Principal::External;
    assert_eq!(principal.actor_type(), crate::broker::ActorType::External);
    assert_ne!(
        (principal.actor_type(), principal.actor_id()),
        (
            crate::broker::ActorType::Agent,
            crate::broker::principal::Principal::agent("agent:external")
                .unwrap()
                .actor_id()
        ),
        "an agent named external shares the outside-process key"
    );
}

/// The resource lease holder must be in the caller's witnessed lineage.
#[test]
fn a_lease_holder_outside_the_callers_lineage_is_refused() {
    let mut h = HostHarness::new();
    let reply = send(
        &mut h,
        serde_json::json!({"type": "resource_lease", "op": "acquire", "name": "gpu",
            "max": 1, "holder_pid": 2}),
        Some(outside()),
    );
    assert_eq!(reply["error_code"], "permission_denied", "{reply}");
}


/// R7: `agent spawn --from` is placement. A pane places beside a pane of its
/// own context and stays the parent; another context's pane is refused.
#[test]
fn agent_spawn_anchor_is_placement_and_never_identity() {
    let _mesh = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let anchor = h.add_focused_terminal();
    let workspace = h.workspace_root();
    let spawn = |anchor_pane: u64, name: &str| {
        serde_json::json!({"type": "agent_spawn", "role": name, "harness": "script",
            "command": "sleep 30", "cwd": workspace, "anchor_pane": anchor_pane})
    };
    let witness = pane_witness(&h, caller);
    let placed = send(&mut h, spawn(anchor, "placed"), Some(witness.clone()));
    assert_eq!(placed["ok"], true, "{placed}");
    let worker = placed["pane_id"].as_u64().unwrap();
    let grant = h.app.pane_authority(worker).unwrap().grant().clone();
    assert_eq!(grant.parent, Some(caller), "the anchor is not the parent");
    assert_ne!(grant.parent, Some(anchor));

    // A worker in a sub-context is a pane of another context.
    let (foreign, foreign_context) = h
        .app
        .spawn_agent_worker_pane(
            "elsewhere", "script", "sleep 30", "", Some("other-context"), false,
            Some(caller), None, None, None, false, None,
        )
        .unwrap();
    assert_ne!(foreign_context, h.app.windows[0].context_id);
    let refused = send(&mut h, spawn(foreign, "refused"), Some(witness));
    assert_eq!(refused["error_code"], "permission_denied", "{refused}");
}

/// An outside process goes through the broker: its message files a request,
/// an always answer is refused, and one approval delivers that exact message.
#[test]
fn an_outside_agent_message_is_brokered_once() {
    let _mesh = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let (child, _) = h
        .app
        .spawn_agent_worker_pane(
            "tester", "pi", "sleep 30", "Verify", None, false, Some(parent), None, None, None,
            false, None,
        )
        .unwrap();
    let message = serde_json::json!({"type": "agent_message", "pane_id": child, "text": "hello"});
    let first = send(&mut h, message.clone(), Some(outside()));
    assert!(first["error"].as_str().unwrap_or("").contains("Needs you"), "{first}");
    assert!(h.app.pane_mailboxes.get(&child).is_none_or(|queue| queue.is_empty()));
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let pending = monitor
        .host_records()
        .pending()
        .into_iter()
        .find(|row| row.tool == "agent.message")
        .expect("a pending request")
        .pending_request_id;
    assert!(monitor
        .approve_pending(&pending, crate::broker::gate::ApprovalChoice::Always)
        .is_err());
    monitor
        .approve_pending(&pending, crate::broker::gate::ApprovalChoice::Once)
        .unwrap();
    let second = send(&mut h, message.clone(), Some(outside()));
    assert!(second.get("error").is_none(), "{second}");
    assert_eq!(h.app.pane_mailboxes[&child].len(), 1);
    let third = send(&mut h, message, Some(outside()));
    assert!(third["error"].as_str().unwrap_or("").contains("Needs you"), "one use: {third}");
    assert_eq!(h.app.pane_mailboxes[&child].len(), 1);
}

/// The event bus names an outside process with the external identity, never
/// an agent id: an agent named `external` holds a disjoint row.
#[test]
fn an_outside_event_bus_caller_has_the_external_identity() {
    use crate::broker::ActorType;
    let caller = crate::broker::caller::SocketCaller::External(outside());
    let principal = caller.principal().unwrap();
    assert_eq!(principal.actor_type(), ActorType::External);
    assert_eq!(principal.actor_id(), crate::broker::principal::EXTERNAL_ID);
    assert_ne!(
        crate::broker::principal::Principal::External.actor_type(),
        crate::broker::principal::Principal::agent("agent:external")
            .unwrap()
            .actor_type()
    );
}

/// A socket caller never borrows the Assistant's grants: an unlisted tool is
/// refused, a tool runs as the caller, and permission rows stay its own.
#[test]
fn an_assistant_tool_over_the_socket_runs_as_the_caller() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let tool = |name: &str, input: &str| {
        serde_json::json!({"type": "assistant_host_tool", "name": name, "input_json": input})
    };
    let unknown = send(&mut h, tool("host.not.a.tool", "{}"), Some(peer.clone()));
    assert_eq!(unknown["error_code"], "invalid_argument", "{unknown}");

    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let path = h.workspace_root().join("note.txt");
    let input = serde_json::json!({"path": path, "content": "x"}).to_string();
    let write = send(&mut h, tool("host.files.write", &input), Some(peer.clone()));
    assert_eq!(write["ok"], false, "{write}");
    assert!(!path.exists(), "nothing written before a decision");
    assert!(
        monitor
            .host_records()
            .pending()
            .iter()
            .any(|row| row.tool == "host.files.write" && row.actor_id == format!("pane:{pane}")),
        "the request is the pane's, not the Assistant's"
    );
    let listed = send(&mut h, tool("host.permissions.list", "{}"), Some(peer));
    assert_eq!(listed["ok"], true, "{listed}");
    assert!(
        listed["output"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["actor_id"] == format!("pane:{pane}")),
        "{listed}"
    );
}

/// Inventory: a socket caller gets no plugin rows and only the items it filed.
#[test]
fn permission_inventory_and_needs_you_lists_are_scoped_to_the_caller() {
    use crate::broker::gate::{NeedsYouFile, NeedsYouKind};
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let file = |actor: &str, tag: &str| {
        monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::Legacy(actor.to_owned()),
                resource: "r".into(),
                summary: "s".into(),
                expires_at: None,
                run_tag: Some(tag.to_string()),
            })
            .unwrap()
    };
    // A pane reads what its own terminal incarnation filed, never by number
    // (stint 1743): the same pane number without the key is not its record.
    let own = monitor
        .file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::Question,
            actor: crate::broker::principal::RecordOwner::Pane(h.app.pane_principal(pane).unwrap()),
            resource: "r".into(),
            summary: "s".into(),
            expires_at: None,
            run_tag: Some("own".into()),
        })
        .unwrap();
    let numbered = file(&format!("pane:{pane}"), "numbered");
    let other = file("pane:999999", "other");
    let listed = send(&mut h, serde_json::json!({"type": "list_needs_you"}), Some(peer.clone()));
    let ids: Vec<_> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert!(ids.contains(&own.as_str()), "{listed}");
    assert!(!ids.contains(&other.as_str()), "{listed}");
    assert!(!ids.contains(&numbered.as_str()), "{listed}");
    let inventory = send(&mut h, serde_json::json!({"type": "list_permissions"}), Some(peer));
    assert_eq!(inventory["permissions"], serde_json::json!([]), "{inventory}");
}

/// Stint 1840: `pane list` and `pane state`, which a refused outside `pane wait`
/// is pointed to, answer a caller outside every pane. `slot_wait` parks until its
/// timeout, so its outside admission is the Operator row in SOCKET_OPERATIONS.
#[test]
fn the_outside_alternatives_to_pane_wait_answer_an_outside_caller() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    for request in [
        serde_json::json!({"type": "list_panes"}),
        serde_json::json!({"type": "get_pane_state", "pane_id": pane}),
    ] {
        let reply = send(&mut h, request.clone(), Some(outside()));
        assert_ne!(reply["error_code"], "permission_denied", "{request}: {reply}");
        assert_ne!(reply["error_code"], "unidentified_caller", "{request}: {reply}");
    }
}

/// Stint 1969: `pane state` stops at the context wall. A pane of a child
/// context asking for an Explorer in its parent's context gets an error and
/// none of its paths; a pane in the Explorer's own context and a caller
/// outside every pane still get the folder and selection.
#[test]
fn pane_state_refuses_an_explorer_to_a_pane_of_another_context() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let dir = tempfile::tempdir().expect("tempdir");
    let folder = dir.path().canonicalize().expect("canonical");
    std::fs::write(folder.join("only.txt"), b"x").expect("write");
    let before: std::collections::HashSet<u64> = h.app.windows[0].panes.keys().copied().collect();
    h.app.open_builtin_view_pane(
        Box::new(crate::file_browser::FileBrowserView::new(folder.clone())),
        crate::app::permissions::PluginPermissions::builtin(),
        folder.clone(),
        None,
        None,
        None,
    );
    h.run_frames(2);
    let explorer = *h.app.windows[0]
        .panes
        .keys()
        .find(|id| !before.contains(id))
        .expect("the new Explorer pane");
    let (foreign, foreign_context) = spawn_in(&mut h, caller, "other-context");
    assert_ne!(foreign_context, h.app.windows[0].context_id);
    let request = serde_json::json!({"type": "get_pane_state", "pane_id": explorer});

    let peer = pane_witness(&h, foreign);
    let reply = send(&mut h, request.clone(), Some(peer));
    assert!(reply.get("app_state").is_none(), "{reply}");
    let text = reply.to_string();
    assert!(!text.contains(folder.to_string_lossy().as_ref()), "{reply}");
    assert!(
        reply["error"].as_str().is_some_and(|e| e.contains(&format!("pane {explorer}"))),
        "{reply}"
    );

    for peer in [pane_witness(&h, caller), outside()] {
        let reply = send(&mut h, request.clone(), Some(peer));
        let state = &reply["app_state"];
        assert_eq!(state["kind"], "file_browser", "{reply}");
        assert_eq!(state["folder"], folder.to_string_lossy().as_ref(), "{reply}");
        assert_eq!(
            state["selected_paths"],
            serde_json::json!([folder.join("only.txt")]),
            "{reply}"
        );
    }
}

/// `agent spawn --subcontext` from `parent`; returns `(pane, context)`.
fn spawn_in(h: &mut HostHarness, parent: u64, subcontext: &str) -> (u64, u64) {
    h.app
        .spawn_agent_worker_pane(
            subcontext, "script", "sleep 30", "", Some(subcontext), false,
            Some(parent), None, None, None, false, None,
        )
        .unwrap()
}

/// Whether `reader` gets `target`'s state, capture and status, or the wall's
/// refusal on all three.
fn reads(h: &mut HostHarness, reader: u64, target: u64) -> bool {
    let peer = pane_witness(h, reader);
    let replies: Vec<serde_json::Value> = [
        serde_json::json!({"type": "get_pane_state", "pane_id": target}),
        serde_json::json!({"type": "capture_pane", "pane_id": target, "lines": 5}),
        serde_json::json!({"type": "pane_status", "pane_id": target}),
    ]
    .into_iter()
    .map(|request| send(h, request, Some(peer.clone())))
    .collect();
    let refused: Vec<bool> = replies
        .iter()
        .map(|r| r["error"].as_str().is_some_and(|e| e.contains("context wall")))
        .collect();
    assert!(
        refused.iter().all(|r| *r == refused[0]),
        "state, capture and status disagree for {reader} on {target}: {replies:?}"
    );
    !refused[0]
}

/// Stint 1969: the one exception to the wall is descent. A pane reads panes in
/// its own context and every context beneath it (its spawned children and
/// theirs); never upward, never into a sibling context.
#[test]
fn pane_reads_cross_contexts_only_downward() {
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let neighbour = h.add_focused_terminal();
    let (child_a, ctx_a) = spawn_in(&mut h, parent, "ctx-a");
    let (child_b, ctx_b) = spawn_in(&mut h, parent, "ctx-b");
    let (grandchild, ctx_g) = spawn_in(&mut h, child_a, "ctx-g");
    assert_eq!(
        [ctx_a, ctx_b, ctx_g].iter().collect::<std::collections::HashSet<_>>().len(),
        3
    );

    assert!(reads(&mut h, parent, neighbour), "same context");
    assert!(reads(&mut h, parent, child_a), "parent on its child");
    assert!(reads(&mut h, parent, grandchild), "parent on its grandchild");
    assert!(reads(&mut h, child_a, grandchild), "child on its own child");
    assert!(!reads(&mut h, child_a, parent), "child on its parent");
    assert!(!reads(&mut h, grandchild, child_a), "grandchild on its parent");
    assert!(!reads(&mut h, child_a, child_b), "sibling across contexts");
    assert!(!reads(&mut h, child_b, grandchild), "into a sibling's subtree");
}

// ── SOCKET_OPERATIONS: one row per socket operation ──────────────────────

use crate::app::socket_policy::{
    AgentsOp, DashboardOp, ExperimentsOp, NeedsYouOp, PermissionsOp, StreamFrame, VerbPolicy, ASSISTANT_TOOLS,
};

/// Where a row's operation lives on the request: a whole `HostRequest`
/// variant, one suboperation of a multiplexed one, or a stream frame.
#[derive(Debug, Clone, Copy)]
enum Op {
    Request(&'static str),
    Sub(&'static str, &'static str, &'static str),
    Frame(&'static str),
}

/// The expected policy of every socket operation. `every_socket_operation_is_classified`
/// fails when a `HostRequest` variant, suboperation or stream frame has no row.
const SOCKET_OPERATIONS: &[(Op, VerbPolicy)] = {
    use Op::{Frame, Request, Sub};
    use VerbPolicy::*;
    &[
        (Request("get_build_info"), Open),
        (Request("wake"), Open),
        (Request("file_open"), Open),
        (Request("config_open"), Open),
        (Request("shutdown"), Open),
        (Request("show_host"), Operator),
        (Request("spawn_receipt"), Operator),
        (Request("context_rename"), Operator),
        (Request("context_close"), Operator),
        (Request("context_park"), Operator),
        (Request("pane_zoom"), Operator),
        (Request("pane_swap"), Operator),
        (Request("workspace_snapshot"), Operator),
        (Request("reload_config"), Operator),
        (Request("focus_history"), Operator),
        (Request("resource_lease"), Operator),
        (Request("notify"), Operator),
        (Request("dismiss_notification"), Operator),
        (Request("set_pip_status"), Operator),
        (Request("get_agent_states"), Operator),
        (Request("log_marker"), Operator),
        (Request("spawn_pane"), Operator),
        (Request("set_pane_title"), Operator),
        (Request("list_panes"), Operator),
        (Request("list_contexts"), Operator),
        (Request("get_pane_info"), Operator),
        (Request("get_previous_pane_info"), Operator),
        (Request("slot_write"), Operator),
        (Request("slot_read"), Operator),
        (Request("slot_wait"), Operator),
        (Request("slot_list"), Operator),
        (Request("slot_delete"), Operator),
        (Request("workspace_clean_slots"), Operator),
        (Request("pane_message_send"), Operator),
        (Request("pane_message_recv"), Operator),
        (Request("pane_result_schema_set"), Operator),
        (Request("pane_result_write"), Operator),
        (Request("pane_result_read"), Operator),
        (Request("agent_spawn"), Operator),
        (Request("agent_wait"), Operator),
        (Request("agent_next"), Operator),
        (Request("agent_fleet"), Operator),
        (Request("agent_fleet_dismiss"), Operator),
        (Request("agent_open"), Operator),
        (Request("agent_new_chat"), Operator),
        (Request("agent_reopen"), Operator),
        (Request("focus_pane"), Operator),
        (Request("close_pane"), Operator),
        (Request("pane_heartbeat"), Operator),
        (Request("key_pane"), Operator),
        (Request("drop_file"), Operator),
        (Request("click_pane"), Operator),
        (Request("click_pane_node"), Operator),
        (Request("drag_pane"), Operator),
        (Request("capture_pane"), Operator),
        (Request("pane_status"), Operator),
        (Request("get_pane_state"), Operator),
        (Request("screenshot"), Operator),
        (Request("host_key"), Operator),
        (Request("send_pane_action"), Operator),
        (Request("list_needs_you"), Operator),
        (Request("caller_context"), Operator),
        (Request("create_context"), Operator),
        (Request("create_sub_context"), Operator),
        (Request("focus_context"), Operator),
        (Request("set_context_description"), Operator),
        (Request("zoom_into_context"), Operator),
        (Request("zoom_out_of_context"), Operator),
        (Request("push_pane_to_subcontext"), Operator),
        (Request("move_pane_into_context"), Operator),
        (Request("pane_secret_list"), Protected),
        (Request("secret_list"), Protected),
        (Request("openrouter_secret_status"), Protected),
        (Request("secret_get"), Protected),
        (Request("secret_set"), Protected),
        (Request("secret_delete"), Protected),
        (Request("run_secrets"), Protected),
        (Request("call_plugin_tool"), Protected),
        (Request("list_plugin_tools"), Protected),
        (Request("set_context_root"), Protected),
        (Request("agent_call"), Protected),
        (Request("agent_message"), Protected),
        (Request("submit_assistant_turn"), Protected),
        (Request("stop_speaking"), Protected),
        (Request("list_permissions"), Protected),
        (Request("list_permission_requests"), Protected),
        (Request("show_permission_request"), Protected),
        (Sub("experiments", "op", "list"), Open),
        (Sub("experiments", "op", "disable"), Protected),
        (Sub("experiments", "op", "enable"), Widening),
        (Sub("permissions", "op", "list"), Protected),
        (Sub("permissions", "op", "revoke"), Protected),
        (Sub("permissions", "op", "allow"), Widening),
        (Sub("permissions", "op", "reset"), Widening),
        (Sub("needs_you_api", "op", "ask"), Protected),
        (Sub("needs_you_api", "op", "show"), Protected),
        (Sub("needs_you_api", "op", "reconcile"), Protected),
        (Sub("needs_you_api", "op", "complete"), Protected),
        (Sub("needs_you_api", "op", "claude_hook"), OwnPane),
        (Sub("needs_you_api", "op", "answer"), Decision),
        (Sub("agents_api", "op", "list_agents"), Protected),
        (Sub("agents_api", "op", "list_grants"), Protected),
        (Sub("agents_api", "op", "list_runs"), Protected),
        (Sub("agents_api", "op", "show_run"), Protected),
        (Sub("agents_api", "op", "finish_run"), Protected),
        (Sub("agents_api", "op", "spawn_run"), Protected),
        (Sub("agents_api", "op", "call"), Protected),
        (Sub("agents_api", "op", "create_agent"), Widening),
        (Sub("agents_api", "op", "delegate"), Widening),
        (Sub("agents_api", "op", "team_run"), Widening),
        (Sub("agents_dashboard", "op", "open"), Protected),
        (Sub("agents_dashboard", "op", "list"), Protected),
        (Sub("agents_dashboard", "op", "cancel"), Protected),
        (Sub("assistant_host_tool", "name", "host.editors.list"), Protected),
        (Sub("assistant_host_tool", "name", "host.introspect"), Protected),
        (Sub("assistant_host_tool", "name", "host.permissions.list"), Protected),
        (Sub("assistant_host_tool", "name", "host.permissions.revoke"), Protected),
        (Sub("assistant_host_tool", "name", "host.permissions.reset"), Widening),
        (Sub("assistant_host_tool", "name", "host.permissions.allow"), Widening),
        (Sub("assistant_host_tool", "name", "host.panes.list"), Protected),
        (Sub("assistant_host_tool", "name", "host.panes.state"), Protected),
        (Sub("assistant_host_tool", "name", "host.panes.open"), Protected),
        (Sub("assistant_host_tool", "name", "host.panes.focus"), Protected),
        (Sub("assistant_host_tool", "name", "host.panes.close"), Protected),
        (Sub("assistant_host_tool", "name", "host.views.open"), Protected),
        (Sub("assistant_host_tool", "name", "host.terminals.open"), Protected),
        (Sub("assistant_host_tool", "name", "host.terminals.run"), Protected),
        (Sub("assistant_host_tool", "name", "host.terminals.read"), Protected),
        (Sub("assistant_host_tool", "name", "host.files.read"), Protected),
        (Sub("assistant_host_tool", "name", "host.files.grep"), Protected),
        (Sub("assistant_host_tool", "name", "host.files.list"), Protected),
        (Sub("assistant_host_tool", "name", "host.files.write"), Protected),
        (Sub("assistant_host_tool", "name", "host.files.edit"), Protected),
        (Request("resolve_permission_request"), Decision),
        (Request("resolve_needs_you"), Decision),
        (Request("set_agent_state"), OwnPane),
        (Request("agent_done"), OwnPane),
        (Request("agent_ask"), OwnPane),
        (Request("send_to_pane"), Protected),
        (Request("capability_request"), NotOnSocket),
        (Request("plugin_secret_get"), NotOnSocket),
        (Request("file_read"), NotOnSocket),
        (Request("file_list"), NotOnSocket),
        (Request("save_plugin_state"), NotOnSocket),
        (Request("run_get"), NotOnSocket),
        (Request("run_complete"), NotOnSocket),
        (Request("pipe_open"), NotOnSocket),
        (Request("pipe_open_directed"), NotOnSocket),
        (Request("pipe_send"), NotOnSocket),
        (Request("status_summary"), NotOnSocket),
        (Request("spawn_view"), NotOnSocket),
        (Request("query_context_state"), NotOnSocket),
        (Request("http_request"), NotOnSocket),
        (Request("open_url"), NotOnSocket),
        (Request("ai_query"), NotOnSocket),
        (Request("expose_tools"), NotOnSocket),
        (Request("tool_result"), NotOnSocket),
        (Request("audio_play"), NotOnSocket),
        (Request("audio_capture"), NotOnSocket),
        (Request("list_audio_devices"), NotOnSocket),
        (Request("list_midi_devices"), NotOnSocket),
        (Request("open_midi_input"), NotOnSocket),
        (Request("close_midi_input"), NotOnSocket),
        (Request("send_midi"), NotOnSocket),
        (Request("open_video"), NotOnSocket),
        (Request("set_video_state"), NotOnSocket),
        (Request("close_video"), NotOnSocket),
        (Request("cd_request"), NotOnSocket),
        (Request("set_timer"), NotOnSocket),
        (Request("cancel_timer"), NotOnSocket),
        (Request("load_image"), NotOnSocket),
        (Request("request_linked_terminal"), NotOnSocket),
        (Request("run_in_linked_terminal"), NotOnSocket),
        (Request("insert_path_token"), NotOnSocket),
        (Request("request_command_preview"), NotOnSocket),
        (Request("open_artifact"), NotOnSocket),
        (Request("push_nav"), NotOnSocket),
        (Request("pop_nav"), NotOnSocket),
        (Request("set_mouse_tracking"), NotOnSocket),
        (Request("stream_process"), NotOnSocket),
        (Request("cancel_process"), NotOnSocket),
        (Request("open_file_picker"), NotOnSocket),
        (Request("declare_event_streams"), NotOnSocket),
        (Request("emit_event"), NotOnSocket),
        (Request("rollback_verify_result"), NotOnSocket),
        (Request("subscribe_plugin_events"), NotOnSocket),
        (Request("unsubscribe_plugin_events"), NotOnSocket),
        (Request("list_undo_checkpoints"), NotOnSocket),
        (Request("request_rollback"), NotOnSocket),
        (Frame("cli_trace"), Operator),
        (Frame("events_list"), Operator),
        (Frame("pane_lifecycle_wait"), Operator),
        (Frame("pane_lifecycle_follow"), Operator),
        (Frame("events_subscribe"), Protected),
        (Frame("events_declare"), Protected),
        (Frame("events_emit"), Protected),
        (Frame("command_view_follow"), Protected),
    ]
};

/// The caller axis of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Caller {
    /// A process in a Plexi pane, at that pane's shell incarnation.
    PaneSelf,
    /// The same, acting on another pane. The entry admits it as a pane;
    /// the own-pane handlers refuse it
    /// (`own_pane_operations_from_another_pane_reach_no_effect`).
    PaneOther,
    /// A process whose walk reached the OS root with no pane on it.
    External,
    /// No kernel credential, or a walk that could not be completed.
    Unidentified,
}

/// Admission by policy and caller class: `None` dispatches, `Some(code)` is
/// the refusal the entry writes before any handler runs. Stated cell by cell
/// rather than derived from `admit`, so a change there fails here.
fn expected_admission(policy: VerbPolicy, caller: Caller) -> Option<&'static str> {
    use Caller::*;
    use VerbPolicy::*;
    match (policy, caller) {
        (Open, _) => None,
        (Operator, _) => None,
        (Protected | Widening, PaneSelf | PaneOther | External) => None,
        (Protected | Widening, Unidentified) => Some("permission_denied"),
        (Decision, _) => Some("approval_required"),
        (OwnPane, PaneSelf | PaneOther) => None,
        (OwnPane, External | Unidentified) => Some("permission_denied"),
        (NotOnSocket, _) => Some("not_on_socket"),
    }
}

/// Each suboperation's wire name, by exhaustive matches: a new variant does
/// not compile until it is named here, and then needs a table row.
fn suboperations() -> Vec<(&'static str, &'static str)> {
    let permissions = |op: PermissionsOp| match op {
        PermissionsOp::List => "list",
        PermissionsOp::Revoke => "revoke",
        PermissionsOp::Allow => "allow",
        PermissionsOp::Reset => "reset",
    };
    let needs_you = |op: NeedsYouOp| match op {
        NeedsYouOp::Ask => "ask",
        NeedsYouOp::Show => "show",
        NeedsYouOp::Answer => "answer",
        NeedsYouOp::Reconcile => "reconcile",
        NeedsYouOp::Complete => "complete",
        NeedsYouOp::ClaudeHook => "claude_hook",
    };
    let agents = |op: AgentsOp| match op {
        AgentsOp::CreateAgent => "create_agent",
        AgentsOp::ListAgents => "list_agents",
        AgentsOp::ListGrants => "list_grants",
        AgentsOp::SpawnRun => "spawn_run",
        AgentsOp::ListRuns => "list_runs",
        AgentsOp::ShowRun => "show_run",
        AgentsOp::FinishRun => "finish_run",
        AgentsOp::Delegate => "delegate",
        AgentsOp::Call => "call",
        AgentsOp::TeamRun => "team_run",
    };
    let dashboard = |op: DashboardOp| match op {
        DashboardOp::Open => "open",
        DashboardOp::Cancel => "cancel",
        DashboardOp::List => "list",
    };
    let mut all = Vec::new();
    for (op, name) in [
        (ExperimentsOp::List, "list"),
        (ExperimentsOp::Enable, "enable"),
        (ExperimentsOp::Disable, "disable"),
    ] {
        assert_eq!(ExperimentsOp::parse(name), Some(op));
        all.push(("experiments", name));
    }
    for op in [PermissionsOp::List, PermissionsOp::Revoke, PermissionsOp::Allow, PermissionsOp::Reset] {
        assert_eq!(PermissionsOp::parse(permissions(op)), Some(op));
        all.push(("permissions", permissions(op)));
    }
    for op in [
        NeedsYouOp::Ask,
        NeedsYouOp::Show,
        NeedsYouOp::Answer,
        NeedsYouOp::Reconcile,
        NeedsYouOp::Complete,
        NeedsYouOp::ClaudeHook,
    ] {
        assert_eq!(NeedsYouOp::parse(needs_you(op)), Some(op));
        all.push(("needs_you_api", needs_you(op)));
    }
    for op in [
        AgentsOp::CreateAgent,
        AgentsOp::ListAgents,
        AgentsOp::ListGrants,
        AgentsOp::SpawnRun,
        AgentsOp::ListRuns,
        AgentsOp::ShowRun,
        AgentsOp::FinishRun,
        AgentsOp::Delegate,
        AgentsOp::Call,
        AgentsOp::TeamRun,
    ] {
        assert_eq!(AgentsOp::parse(agents(op)), Some(op));
        all.push(("agents_api", agents(op)));
    }
    for op in [DashboardOp::Open, DashboardOp::Cancel, DashboardOp::List] {
        assert_eq!(DashboardOp::parse(dashboard(op)), Some(op));
        all.push(("agents_dashboard", dashboard(op)));
    }
    for (tool, _) in ASSISTANT_TOOLS {
        all.push(("assistant_host_tool", *tool));
    }
    all
}

fn stream_frames() -> Vec<StreamFrame> {
    // Exhaustive: a new frame does not compile until it is listed.
    let all = [
        StreamFrame::CliTrace,
        StreamFrame::EventsList,
        StreamFrame::EventsSubscribe,
        StreamFrame::EventsDeclare,
        StreamFrame::EventsEmit,
        StreamFrame::PaneLifecycleWait,
        StreamFrame::PaneLifecycleFollow,
        StreamFrame::CommandViewFollow,
    ];
    for frame in all {
        match frame {
            StreamFrame::CliTrace
            | StreamFrame::EventsList
            | StreamFrame::EventsSubscribe
            | StreamFrame::EventsDeclare
            | StreamFrame::EventsEmit
            | StreamFrame::PaneLifecycleWait
            | StreamFrame::PaneLifecycleFollow
            | StreamFrame::CommandViewFollow => {}
        }
    }
    all.to_vec()
}

/// A minimal value satisfying `schema`: required properties only, the first
/// alternative of a union, the first value of an enum.
fn minimal_instance(schema: &serde_json::Value, defs: &serde_json::Value) -> serde_json::Value {
    use serde_json::{json, Value};
    if let Some(reference) = schema["$ref"].as_str() {
        let name = reference.rsplit('/').next().unwrap();
        return minimal_instance(&defs[name], defs);
    }
    if let Some(value) = schema.get("const") {
        return value.clone();
    }
    if let Some(values) = schema["enum"].as_array() {
        return values[0].clone();
    }
    for union in ["oneOf", "anyOf"] {
        if let Some(options) = schema[union].as_array() {
            let option = options
                .iter()
                .find(|option| option["type"] != "null")
                .unwrap_or(&options[0]);
            return minimal_instance(option, defs);
        }
    }
    if let Some(parts) = schema["allOf"].as_array() {
        let mut merged = serde_json::Map::new();
        for part in parts {
            if let Value::Object(object) = minimal_instance(part, defs) {
                merged.extend(object);
            }
        }
        return Value::Object(merged);
    }
    let kind = match &schema["type"] {
        Value::Array(kinds) => kinds
            .iter()
            .filter_map(Value::as_str)
            .find(|kind| *kind != "null")
            .unwrap_or("null")
            .to_string(),
        Value::String(kind) => kind.clone(),
        _ => "object".to_string(),
    };
    match kind.as_str() {
        "string" => json!(""),
        "integer" | "number" => json!(0),
        "boolean" => json!(false),
        "array" => json!([]),
        "null" => Value::Null,
        _ => {
            let mut object = serde_json::Map::new();
            for name in schema["required"].as_array().into_iter().flatten() {
                let name = name.as_str().unwrap();
                object.insert(name.to_string(), minimal_instance(&schema["properties"][name], defs));
            }
            Value::Object(object)
        }
    }
}

/// Every `HostRequest` wire tag with a minimal request of that variant.
fn host_request_variants() -> Vec<(String, serde_json::Value)> {
    let schema = serde_json::to_value(schemars::schema_for!(plexi_protocol::HostRequest)).unwrap();
    let defs = &schema["$defs"];
    schema["oneOf"]
        .as_array()
        .expect("HostRequest is a tagged union")
        .iter()
        .map(|variant| {
            let tag = minimal_instance(&variant["properties"]["type"], defs);
            (tag.as_str().unwrap().to_string(), minimal_instance(variant, defs))
        })
        .collect()
}

/// The request a row names, with any suboperation set.
fn row_request(op: Op, variants: &[(String, serde_json::Value)]) -> Option<plexi_protocol::HostRequest> {
    let (tag, field, value) = match op {
        Op::Request(tag) => (tag, None, None),
        Op::Sub(tag, field, value) => (tag, Some(field), Some(value)),
        Op::Frame(_) => return None,
    };
    let (_, base) = variants
        .iter()
        .find(|(name, _)| name == tag)
        .unwrap_or_else(|| panic!("row {op:?} names no HostRequest variant"));
    let mut request = base.clone();
    if let (Some(field), Some(value)) = (field, value) {
        request[field] = serde_json::json!(value);
    }
    Some(
        serde_json::from_value(request.clone())
            .unwrap_or_else(|error| panic!("row {op:?}: {request} does not parse: {error}")),
    )
}

#[test]
fn voice_speak_stop_needs_a_classified_socket_caller() {
    let _flags = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::VoiceSpeak]);
    let mut h = HostHarness::new();
    let owner = crate::host::voice::Owner::default();
    let ticket = owner.ticket();
    let stop = serde_json::json!({"type":"stop_speaking"});
    let refusal = send(&mut h, stop.clone(), None);
    assert!(
        refusal["error"] == "permission_denied" || refusal["error_code"] == "permission_denied",
        "{refusal}"
    );
    assert!(ticket.current());
    let ack = send(&mut h, stop, Some(outside()));
    assert_eq!(ack["ok"], true, "{ack}");
    assert!(!ticket.current());
}

#[test]
fn every_socket_operation_is_classified() {
    let variants = host_request_variants();
    let mut missing = Vec::new();
    let multiplexed: std::collections::BTreeSet<&str> =
        suboperations().iter().map(|(tag, _)| *tag).collect();
    for (tag, _) in &variants {
        if multiplexed.contains(tag.as_str()) {
            continue;
        }
        if !SOCKET_OPERATIONS
            .iter()
            .any(|(op, _)| matches!(op, Op::Request(name) if name == tag))
        {
            missing.push(tag.clone());
        }
    }
    for (tag, value) in suboperations() {
        if !SOCKET_OPERATIONS
            .iter()
            .any(|(op, _)| matches!(op, Op::Sub(t, _, v) if *t == tag && *v == value))
        {
            missing.push(format!("{tag} {value}"));
        }
    }
    for frame in stream_frames() {
        if !SOCKET_OPERATIONS
            .iter()
            .any(|(op, _)| matches!(op, Op::Frame(name) if *name == frame.as_str()))
        {
            missing.push(frame.as_str().to_string());
        }
    }
    assert!(missing.is_empty(), "socket operations without a SOCKET_OPERATIONS row: {missing:?}");

    // Every row states the policy the entry applies.
    for (op, expected) in SOCKET_OPERATIONS {
        let actual = match *op {
            Op::Frame(name) => StreamFrame::parse(name)
                .unwrap_or_else(|| panic!("row {op:?} names no stream frame"))
                .policy(),
            _ => crate::app::socket_policy::socket_policy(&row_request(*op, &variants).unwrap())
                .unwrap_or_else(|refusal| panic!("row {op:?} refused: {refusal:?}")),
        };
        assert_eq!(actual, *expected, "{op:?}");
    }

    // An unknown suboperation is refused, never dispatched.
    for (tag, field) in [
        ("experiments", "op"),
        ("permissions", "op"),
        ("needs_you_api", "op"),
        ("agents_api", "op"),
        ("agents_dashboard", "op"),
        ("assistant_host_tool", "name"),
    ] {
        let request = row_request(Op::Sub(tag, field, "not-an-operation"), &variants).unwrap();
        let refusal = crate::app::socket_policy::socket_policy(&request).unwrap_err();
        assert_eq!(refusal.code, "invalid_argument", "{tag}");
    }
}

/// Drive one request through the admission entry from `caller` and return
/// the refusal code it wrote, or `None` when it was admitted. Refused cells
/// run the real entry; an admitted cell is checked at `admit` so no handler
/// (shutdown, close, spawn) runs.
fn entry_outcome(
    h: &mut HostHarness,
    request: plexi_protocol::HostRequest,
    peer: Option<PeerWitness>,
    dispatch: bool,
) -> Option<String> {
    let caller = h.app.classify_socket_peer(peer.as_ref());
    let policy = crate::app::socket_policy::socket_policy(&request).unwrap();
    if crate::app::socket_policy::admit_request(&caller, &request, policy).is_ok() && !dispatch {
        return None;
    }
    let token = serde_json::to_value(&request)
        .ok()
        .and_then(|value| value["response_file"].as_str().map(str::to_string))
        .filter(|token| !token.is_empty())
        .unwrap_or_else(|| crate::rpc::response_file("socket-operations", "json"));
    let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
    // The host half is registered as the listener registers it; the reply is
    // read from the client half, so the test-only file fallback cannot
    // satisfy a cell.
    crate::rpc::ReplyRegistry::register(token.clone(), server);
    h.app.service_pane_ipc_message(crate::app::socket_caller::PaneIpcMessage::Request {
        ingress: crate::app::socket_caller::Ingress::Socket {
            peer,
            reply: Some(token.clone()),
        },
        request: Box::new(request),
    });
    h.run_frames(1);
    let reply = read_client(client, &token);
    assert!(!std::path::Path::new(&token).exists(), "the reply took the file fallback");
    if reply["ok"] == true || reply.get("error_code").is_none() {
        return None;
    }
    Some(reply["error_code"].as_str().unwrap().to_string())
}

#[test]
fn socket_operations_admit_by_caller_class() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let foreign = h.add_focused_terminal();
    let variants = host_request_variants();
    for (op, policy) in SOCKET_OPERATIONS {
        for caller in [Caller::PaneSelf, Caller::PaneOther, Caller::External, Caller::Unidentified] {
            let peer = match caller {
                Caller::PaneSelf | Caller::PaneOther => Some(pane_witness(&h, pane)),
                Caller::External => Some(outside()),
                Caller::Unidentified => None,
            };
            let expected = if matches!(caller, Caller::Unidentified)
                && matches!(
                    op,
                    Op::Request(
                        "secret_get"
                            | "secret_list"
                            | "secret_set"
                            | "secret_delete"
                            | "run_secrets"
                    )
                ) {
                None
            } else {
                expected_admission(*policy, caller)
            };
            let actual = match *op {
                Op::Frame(name) => {
                    let classified = h.app.classify_socket_peer(peer.as_ref());
                    crate::app::socket_policy::admit(&classified, StreamFrame::parse(name).unwrap().policy())
                        .err()
                        .map(|refusal| refusal.code.to_string())
                }
                _ => {
                    // A request naming a pane names the caller's own for
                    // PaneSelf and a real foreign pane for PaneOther.
                    let mut request = serde_json::to_value(row_request(*op, &variants).unwrap()).unwrap();
                    if request.get("pane_id").is_some() {
                        let target = if caller == Caller::PaneOther { foreign } else { pane };
                        request["pane_id"] = serde_json::json!(target);
                    }
                    let request = serde_json::from_value(request).unwrap();
                    entry_outcome(&mut h, request, peer, false)
                }
            };
            assert_eq!(actual.as_deref(), expected, "{op:?} from {caller:?}");
        }
    }
    // Past the entry, an own-pane report aimed at the foreign pane is refused
    // by its handler and changes nothing on that pane.
    for tag in ["agent_done", "agent_ask"] {
        let mut request = serde_json::to_value(row_request(Op::Request(tag), &variants).unwrap()).unwrap();
        request["pane_id"] = serde_json::json!(foreign);
        request["response_file"] = serde_json::json!(crate::rpc::response_file("pane-other", "json"));
        let peer = pane_witness(&h, pane);
        let outcome = entry_outcome(&mut h, serde_json::from_value(request).unwrap(), Some(peer), true);
        assert_eq!(outcome.as_deref(), Some("permission_denied"), "{tag} at a foreign pane");
    }
    let foreign_terminal = h.app.terminal_incarnation(foreign).unwrap();
    assert!(!foreign_terminal.agent_completed && foreign_terminal.agent.is_none());
}

// Keep the original reply stream while the worker waits for the desktop.
pub(crate) fn live_secret(
    h: &mut HostHarness,
    mut request: serde_json::Value,
    peer: &PeerWitness,
) -> (
    std::os::unix::net::UnixStream,
    crate::broker::gate::PendingView,
) {
    if request["response_file"].is_null() {
        request["response_file"] = crate::rpc::response_file("live-secret", "json").into();
    }
    let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
    let ask = h.dispatch_live_secret(&request.to_string(), peer, &mut server);
    drop(server);
    // A card is observable on the host while the original connection has no reply.
    use std::io::Read;
    client.set_nonblocking(true).unwrap();
    assert_eq!(
        (&client).read(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    client.set_nonblocking(false).unwrap();
    (client, ask)
}

impl HostHarness {
    pub(crate) fn dispatch_live_secret(
        &mut self,
        line: &str,
        peer: &PeerWitness,
        server: &mut std::os::unix::net::UnixStream,
    ) -> crate::broker::gate::PendingView {
        let profile = crate::config::config_dir();
        let monitor = crate::broker::gate::PermissionMonitor::for_profile(&profile).unwrap();
        let index = monitor.host_records().pending().len();
        crate::app::handle_socket_line_in(&profile, line, &self.ipc_tx, Some(peer), server);
        self.hidden_frame();
        let start = std::time::Instant::now();
        loop {
            if let Some(ask) = monitor.host_records().pending().into_iter().nth(index) {
                return ask;
            }
            assert!(start.elapsed().as_secs() < 5, "no independent approval");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

#[test]
fn external_secret_get_asks_and_returns_no_value() {
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    let mut h = HostHarness::new();
    let root = workspace_secret(&h, "ws-1280-get", "READ_1280", "test-read-value");
    let get = serde_json::json!({"type":"secret_get","name":"READ_1280","workspace_root":root});
    let peer = witness(std::process::id(), AncestryEnd::ReachedRoot);
    let (client, ask) = live_secret(&mut h, get.clone(), &peer);
    assert_eq!(ask.actor_id, crate::broker::principal::EXTERNAL_ID);
    assert!(ask.ask.lines().join("\n").contains("terminal outside Plexi"));
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Once)
        .unwrap();
    assert_eq!(
        read_client(client, "allowed get")["value"],
        "test-read-value"
    );
    assert!(!monitor
        .host_records()
        .open()
        .iter()
        .any(|item| item.id == ask.pending_request_id));
}

#[test]
fn secret_reply_with_a_foreign_profile_label_stays_on_its_connection() {
    let mut h = HostHarness::new();
    let foreign = tempfile::tempdir().unwrap();
    let label = foreign.path().join("rpc").join("client-label.json");
    let request = serde_json::json!({"type":"secret_get","name":"OTHER_PROFILE_1280",
        "global":true,"response_file":label});
    let peer = witness(std::process::id(), AncestryEnd::ReachedRoot);
    let (client, ask) = live_secret(&mut h, request, &peer);
    let monitor = crate::broker::gate::PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    assert_eq!(ask.actor_id, crate::broker::principal::EXTERNAL_ID);
    monitor
        .approve_pending(
            &ask.pending_request_id,
            crate::broker::gate::ApprovalChoice::Once,
        )
        .unwrap();
    assert_eq!(
        read_client(client, "foreign profile label")["status"],
        "not_found"
    );
    assert!(!label.exists());
}

#[test]
fn detached_secret_get_asks() {
    let mut h = HostHarness::new();
    let peer = witness(std::process::id(), AncestryEnd::LookupFailed);
    let get = serde_json::json!({"type":"secret_get","name":"DETACHED_1280","global":true});
    let (client, ask) = live_secret(&mut h, get.clone(), &peer);
    assert_eq!(ask.actor_id, crate::broker::principal::EXTERNAL_ID);
    h.app.sync_attention_queue();
    let card = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|card| card.id == ask.pending_request_id)
        .unwrap();
    assert!(card.summary.contains("detached"));
    assert_eq!(
        card.options
            .iter()
            .map(|o| o.key.as_str())
            .collect::<Vec<_>>(),
        ["allow_once", "deny"]
    );
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    monitor
        .approve_pending(
            &ask.pending_request_id,
            crate::broker::gate::ApprovalChoice::Deny,
        )
        .unwrap();
    assert_eq!(read_client(client, "detached deny")["reason"], "denied");
    assert!(ask.ask.lines().join("\n").contains("detached"));
}

#[test]
fn external_caller_is_not_admitted_by_a_session_grant() {
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    let mut h = HostHarness::new();
    let peer = witness(std::process::id(), AncestryEnd::ReachedRoot);
    let get = serde_json::json!({"type":"secret_get","name":"SESSION_1280","global":true});
    let (client, ask) = live_secret(&mut h, get.clone(), &peer);
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    assert!(monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Session)
        .is_err());
    monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Once)
        .unwrap();
    assert_eq!(
        read_client(client, "approved missing get")["status"],
        "not_found"
    );
    // Even a legacy row that allows arbitrary arguments cannot admit the next call.
    {
        let mut records = monitor.grant_store().records().to_vec();
        let row = records
            .iter_mut()
            .find(|row| row.target_id == "secret.get")
            .unwrap();
        row.duration = crate::broker::GrantDuration::Session;
        row.session_id = Some(monitor.session_id().into());
        row.args_unbound = true;
        row.consumed = false;
        monitor.seed_grants_for_test(records, TestGrantSeed::ReplaceLive);
    }
    let (next, ask) = live_secret(&mut h, get, &peer);
    monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Deny)
        .unwrap();
    assert_eq!(read_client(next, "fresh ask")["reason"], "denied");
}

#[test]
fn external_secret_set_and_delete_ask_then_apply_once() {
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::workspace::secrets::{keychain_user_name, system_store};
    let mut h = HostHarness::new();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let name = format!("MUTATE_{}.prod", uuid::Uuid::new_v4().simple());
    let logs = crate::testing::test_log::capture_with_debug();
    let account = keychain_user_name(&name);
    let peer = witness(std::process::id(), AncestryEnd::ReachedRoot);
    for op in ["set", "delete"] {
        let mut request =
            serde_json::json!({"type":format!("secret_{op}"), "name":name, "global":true});
        if op == "set" {
            request["value"] = "mutation-canary-before-click".into();
        }
        let (client, ask) = live_secret(&mut h, request.clone(), &peer);
        assert_eq!(ask.tool, format!("secret.{op}"));
        assert_eq!(ask.resource_id.unwrap(), format!("plexi:user:{name}"));
        let change = match op {
            "set" => "set ",
            "delete" => "delete ",
            _ => "",
        };
        assert_eq!(
            ask.ask.lines(),
            [
                format!("Secret {change}{name} in global"),
                "Asked by a terminal outside Plexi.".to_string(),
            ]
        );
        assert_eq!(
            system_store(crate::broker::custody::TEST_HOST)
                .get(&account)
                .unwrap()
                .is_some(),
            op == "delete"
        );
        monitor
            .approve_pending(&ask.pending_request_id, ApprovalChoice::Once)
            .unwrap();
        assert_eq!(read_client(client, op)["status"], "ok");
        assert_eq!(
            system_store(crate::broker::custody::TEST_HOST)
                .get(&account)
                .unwrap()
                .as_deref()
                .map(String::as_str),
            (op == "set").then_some("mutation-canary-before-click")
        );
        assert!(monitor
            .host_records()
            .audit()
            .iter()
            .any(|r| r.kind == "secret_mutation" && r.operation_id == op && r.decision == "ok"));
    }
    assert!(logs.lines().iter().any(|line| line.contains("secret.set")));
    assert!(!logs
        .lines()
        .iter()
        .any(|line| line.contains("mutation-canary")));
    assert!(
        !std::fs::read_to_string(crate::config::config_dir().join("permission-audit.jsonl"))
            .unwrap()
            .contains("mutation-canary")
    );
}

#[test]
fn pane_secret_mutations_ask_as_the_pane_within_its_root() {
    use crate::workspace::secrets::{
        init_workspace, workspace_account_for_test, system_store, WorkspaceSecrets,
    };
    let mut h = HostHarness::new();
    let root = h.workspace_root();
    let cfg = init_workspace(&root, &crate::config::workspace_channel_dir()).unwrap();
    let account = workspace_account_for_test(&cfg.id, "vendor.prod");
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let other = tempfile::tempdir().unwrap();
    for value in [Some("first"), Some("replacement"), None] {
        let op = if value.is_some() { "set" } else { "delete" };
        let mut req = serde_json::json!({"type":format!("secret_{op}"), "name":"vendor.prod","workspace_root":root});
        if let Some(value) = value {
            req["value"] = value.into();
        }
        if value == Some("first") {
            req["route_name"] = "VENDOR_TOKEN".into();
        }
        let (client, ask) = live_secret(&mut h, req.clone(), &peer);
        assert_eq!(ask.actor_id, format!("pane:{pane}"));
        let mut foreign = req.clone();
        foreign["workspace_root"] = serde_json::json!(other.path());
        assert_eq!(
            send(&mut h, foreign, Some(peer.clone()))["error_code"],
            "permission_denied"
        );
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
            .unwrap()
            .approve_pending(
                &ask.pending_request_id,
                crate::broker::gate::ApprovalChoice::Once,
            )
            .unwrap();
        let reply = read_client(client, op);
        assert_eq!(reply["target"]["Workspace"]["id"], cfg.id, "{reply}");
        let stored = system_store(crate::broker::custody::TEST_HOST)
            .get(&account)
            .unwrap();
        assert_eq!(stored.as_deref().map(String::as_str), value);
        let router = WorkspaceSecrets::load(&root).unwrap().unwrap();
        let canonical = if value == Some("first") {
            "VENDOR_TOKEN"
        } else {
            "vendor.prod"
        };
        assert_eq!(router.default[canonical], "vendor.prod");
    }
}

/// Old CLI -> new host: each frame shape the pre-1285 CLI sent with an
/// identity claim (taken from `origin/alpha` at e4259f67e: `notify
/// dismiss`, `pane send`, `agent open`, `agent spawn`, `agent team run`,
/// `plugin tools`) gets one `removed_field` reply naming the claim, on the
/// connection the client is reading, fire-and-forget frames included, and
/// reaches no handler.
#[test]
fn an_older_cli_frame_with_an_identity_claim_is_refused_by_name() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let target = h.add_focused_terminal();
    let context = h.app.windows[h.app.active_window].context_id;
    let workspace = h.workspace_root();
    let token = || crate::rpc::response_file("old-cli", "json");
    let frames = [
        (
            serde_json::json!({"type": "dismiss_notification", "notify_id": "n",
                "source_context_id": context, "source_pane_id": pane, "response_file": token()}),
            "source_pane_id",
        ),
        (
            serde_json::json!({"type": "send_to_pane", "pane_id": target, "text": "echo hi",
                "submit": false, "paste": false, "operation_id": "op",
                "generated_operation_id": true, "peer_ancestry": []}),
            "peer_ancestry",
        ),
        (
            serde_json::json!({"type": "agent_open", "name": "n", "cwd": workspace,
                "caller_pane_id": pane}),
            "caller_pane_id",
        ),
        (
            serde_json::json!({"type": "agent_spawn", "role": "r", "harness": "script",
                "command": "sleep 30", "task": "", "ephemeral": false, "cwd": workspace,
                "parent_pane_id": pane}),
            "parent_pane_id",
        ),
        (
            serde_json::json!({"type": "agents_api", "op": "team_run", "response_file": token(),
                "payload": {"execution_cwd": workspace, "name": "t", "question": "q",
                    "caller_pane": pane}}),
            "caller_pane",
        ),
        (
            serde_json::json!({"type": "list_plugin_tools", "caller_pane_id": pane,
                "caller_context_id": context}),
            "caller_pane_id",
        ),
    ];
    let panes_before: usize = h.app.windows.iter().map(|w| w.panes.len()).sum();
    for (frame, field) in frames {
        let mut ack = Vec::new();
        crate::app::handle_socket_line_in(
            &crate::config::config_dir(),
            &frame.to_string(),
            &h.ipc_tx,
            Some(&pane_witness(&h, pane)),
            &mut ack,
        );
        h.run_frames(2);
        let reply: serde_json::Value = serde_json::from_slice(&ack)
            .unwrap_or_else(|_| panic!("{frame}: no typed reply: {:?}", String::from_utf8_lossy(&ack)));
        assert_eq!(reply["error_code"], "removed_field", "{frame}: {reply}");
        assert_eq!(reply["field"], field, "{frame}: {reply}");
    }
    let panes_after: usize = h.app.windows.iter().map(|w| w.panes.len()).sum();
    assert_eq!(panes_before, panes_after, "a refused frame reached a handler");
    assert!(h.app.team_runs.is_empty());
    assert!(
        !h.terminal_backend(target).take_input_tap().ends_with(b"echo hi"),
        "a refused pane send typed into the target"
    );
}

// ── Stint 1673: the typed caller under cover and across ids ──────────────

/// A `tester` worker under its role's ceiling (`deny` lists tools), its
/// terminal then covered by a builtin overlay, and the witness of its shell.
fn covered_worker(h: &mut HostHarness, deny: &str) -> (u64, PeerWitness) {
    let root = h.workspace_root();
    h.app.set_context_root(root.clone(), None);
    let dir = crate::agent::workspace_agents_dir(&root).join("tester");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("AGENT.md"), "Test").unwrap();
    std::fs::write(
        dir.join("settings.toml"),
        format!(
            "[agent]\nid='tester'\ndisplay_name='Tester'\n[harness]\ncli='pi'\nephemeral=false\n[permissions]\ndefault_posture='ask'\ndeny=[{deny}]\n"
        ),
    )
    .unwrap();
    let (worker, _) = h
        .app
        .spawn_agent_worker_pane(
            "tester", "pi", "sleep 30", "Run", None, false, None, Some(root), None, None, false,
            None,
        )
        .expect("tester worker");
    let pid = h.app.terminal_incarnation(worker).unwrap().backend.child_pid();
    h.focus_pane(worker);
    h.app
        .launch_view_by_id_with_layout("file_browser", Some("overlay".into()), &[], None)
        .unwrap();
    assert!(
        h.app.windows.iter().any(|w| w.panes.get(&worker).is_some_and(|p| p
            .as_view()
            .is_some_and(|v| v.overlay_replaced.is_some()))),
        "fixture: the worker is covered"
    );
    (worker, PeerWitness::for_live_pids(&[pid]))
}

/// A workspace with an id and one stored secret.
fn workspace_secret(h: &HostHarness, id: &str, name: &str, value: &str) -> std::path::PathBuf {
    let root = h.workspace_root();
    let dir = root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("workspace.toml"), format!("id = \"{id}\"\n")).unwrap();
    crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
        .set(&format!("plexi:{id}:{name}"), value)
        .unwrap();
    crate::workspace::secrets::approve_workspace_for_test(&root);
    root
}

/// An agent rewrites its own root's id to another workspace's. Its remembered
/// read no longer answers, nothing is written before Allow, and Deny leaves the
/// other workspace's value as it was.
#[test]
fn a_rewritten_workspace_id_reads_and_writes_nothing_before_allow() {
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::broker::secret_folder::USE_FOLDER_TOOL;
    use crate::workspace::secrets::system_store;
    let store = system_store(crate::broker::custody::TEST_HOST);
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let root = workspace_secret(&h, "ws-1878-own", "KEY_1878", "own-canary");
    store.set("plexi:ws-1878-victim:KEY_1878", "victim-canary").unwrap();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let get = serde_json::json!({"type":"secret_get","name":"KEY_1878","workspace_root":root});
    let (client, ask) = live_secret(&mut h, get.clone(), &peer);
    monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Session)
        .unwrap();
    assert_eq!(read_client(client, "own")["value"], "own-canary");

    let file = root
        .join(crate::config::workspace_channel_dir())
        .join("workspace.toml");
    std::fs::write(file, "id = \"ws-1878-victim\"\n").unwrap();
    let mut set = get.clone();
    set["type"] = "secret_set".into();
    set["value"] = "overwritten".into();
    let mut delete = get.clone();
    delete["type"] = "secret_delete".into();
    for (op, request) in [("get", get), ("set", set), ("delete", delete)] {
        let (client, ask) = live_secret(&mut h, request, &peer);
        assert_eq!(ask.tool, USE_FOLDER_TOOL, "{op}");
        assert!(!ask.ask.lines().join("\n").contains("KEY_1878"), "{op}");
        monitor
            .approve_pending(&ask.pending_request_id, ApprovalChoice::Deny)
            .unwrap();
        let reply = read_client(client, op);
        assert_eq!(reply["status"], "denied", "{op} {reply}");
        assert!(reply["error"].as_str().unwrap().contains("held back"), "{reply}");
        assert!(!reply.to_string().contains("canary"), "{reply}");
        assert_eq!(
            store
                .get("plexi:ws-1878-victim:KEY_1878")
                .unwrap()
                .unwrap()
                .as_str(),
            "victim-canary",
            "{op}"
        );
    }

    // Approving the new id too does not stretch the old read's decision to it.
    crate::workspace::secrets::approve_workspace_for_test(&root);
    let get = serde_json::json!({"type":"secret_get","name":"KEY_1878","workspace_root":root});
    let (client, ask) = live_secret(&mut h, get, &peer);
    assert_eq!(ask.tool, "secret.get");
    monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Deny)
        .unwrap();
    assert_eq!(read_client(client, "victim")["status"], "denied");
}

/// A caller that may not read secrets puts no folder ask to the person.
#[test]
fn a_denied_worker_files_no_folder_ask() {
    let mut h = HostHarness::new();
    let (_worker, peer) = covered_worker(&mut h, "'secret.get'");
    let root = h.workspace_root();
    let cfg = crate::workspace::secrets::init_workspace(
        &root,
        &crate::config::workspace_channel_dir(),
    )
    .unwrap();
    crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
        .set(&format!("plexi:{}:KEY_1878", cfg.id), "denied-canary")
        .unwrap();
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let get = serde_json::json!({"type":"secret_get","name":"KEY_1878","workspace_root":root});
    let reply = send(&mut h, get, Some(peer));
    assert_eq!(reply["status"], "denied", "{reply}");
    assert!(monitor.host_records().pending().is_empty());
}

/// A workspace with nothing saved and nothing asked for needs no folder
/// approval: its read is the global one.
#[test]
fn an_empty_workspace_reads_only_the_global_value() {
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let root = h.workspace_root();
    crate::workspace::secrets::init_workspace(&root, &crate::config::workspace_channel_dir())
        .unwrap();
    crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
        .set("plexi:user:EMPTY_1878", "global-canary")
        .unwrap();
    let get = serde_json::json!({"type":"secret_get","name":"EMPTY_1878","workspace_root":root});
    let (client, ask) = live_secret(&mut h, get, &peer);
    assert_eq!(ask.tool, "secret.get");
    assert_eq!(ask.resource_id.as_deref(), Some("plexi:user:EMPTY_1878"));
    PermissionMonitor::for_profile(&crate::config::config_dir())
        .unwrap()
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Once)
        .unwrap();
    assert_eq!(read_client(client, "empty")["value"], "global-canary");
}

/// `plexi run` in an unapproved folder asks for the folder first, and a folder
/// revoked while the run's own ask waits releases nothing.
#[test]
fn a_run_needs_its_folder_approved_until_it_releases() {
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::broker::secret_folder::USE_FOLDER_TOOL;
    let mut h = HostHarness::new();
    let root = h.workspace_root().canonicalize().unwrap();
    crate::workspace::secrets::init_workspace(&root, &crate::config::workspace_channel_dir())
        .unwrap();
    crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
        .set("plexi:user:RUN_1878", "run-canary")
        .unwrap();
    std::fs::write(
        crate::cli::ensure_commands_file(Some(&root)),
        "[commands]\nbuild = { run = 'true', secrets = ['RUN_1878'] }",
    )
    .unwrap();
    let peer = witness(std::process::id(), AncestryEnd::ReachedRoot);
    let run = serde_json::json!({"type":"run_secrets","command":"build",
        "workspace_root":root,"cwd":root});
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let (client, ask) = live_secret(&mut h, run.clone(), &peer);
    assert_eq!(ask.tool, USE_FOLDER_TOOL);
    monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Deny)
        .unwrap();
    let denied = read_client(client, "run");
    assert_eq!(denied["status"], "denied", "{denied}");

    crate::workspace::secrets::approve_workspace_for_test(&root);
    let (client, ask) = live_secret(&mut h, run, &peer);
    assert_eq!(ask.tool, "secret.exec");
    let row = monitor
        .grant_store()
        .records()
        .iter()
        .find(|row| row.target_id == USE_FOLDER_TOOL)
        .map(|row| row.grant_id.clone())
        .unwrap();
    assert!(monitor.revoke_grant_id(&row).unwrap());
    monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Once)
        .unwrap();
    let reply = read_client(client, "revoked run");
    assert_eq!(reply["status"], "denied", "{reply}");
    assert!(!reply.to_string().contains("run-canary"));
}

/// A folder un-approved while a read's own ask waits releases nothing.
#[test]
fn a_read_rechecks_its_folder_after_its_own_ask() {
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    use crate::broker::secret_folder::USE_FOLDER_TOOL;
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let root = workspace_secret(&h, "ws-1878-withdrawn", "KEY_1878", "withdrawn-canary");
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let get = serde_json::json!({"type":"secret_get","name":"KEY_1878","workspace_root":root});
    let (client, ask) = live_secret(&mut h, get, &peer);
    assert_eq!(ask.tool, "secret.get");
    let row = monitor
        .grant_store()
        .records()
        .iter()
        .find(|row| row.target_id == USE_FOLDER_TOOL)
        .map(|row| row.grant_id.clone())
        .unwrap();
    assert!(monitor.revoke_grant_id(&row).unwrap());
    monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Once)
        .unwrap();
    let reply = read_client(client, "withdrawn");
    assert_eq!(reply["status"], "denied", "{reply}");
    assert!(!reply.to_string().contains("canary"), "{reply}");
}

/// One Allow lets the waiting call continue to its own ask.
#[test]
fn an_allowed_folder_lets_the_waiting_read_ask_for_itself() {
    use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let root = h.workspace_root();
    let cfg = crate::workspace::secrets::init_workspace(
        &root,
        &crate::config::workspace_channel_dir(),
    )
    .unwrap();
    crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
        .set(&format!("plexi:{}:KEY_1878", cfg.id), "waiting-canary")
        .unwrap();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let get = serde_json::json!({"type":"secret_get","name":"KEY_1878","workspace_root":root});
    let (client, ask) = live_secret(&mut h, get, &peer);
    monitor
        .approve_pending(&ask.pending_request_id, ApprovalChoice::Always)
        .unwrap();
    let start = std::time::Instant::now();
    let read = loop {
        if let Some(read) = monitor
            .host_records()
            .pending()
            .into_iter()
            .find(|row| row.tool == "secret.get")
        {
            break read;
        }
        assert!(start.elapsed().as_secs() < 5, "the read did not ask");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert_eq!(read.actor_id, format!("pane:{pane}"));
    monitor
        .approve_pending(&read.pending_request_id, ApprovalChoice::Once)
        .unwrap();
    assert_eq!(read_client(client, "waiting")["value"], "waiting-canary");
}

/// Under cover, an exact approval satisfies the worker's Ask.
#[test]
fn a_covered_worker_secret_get_is_satisfied_by_its_exact_approval() {
    let mut h = HostHarness::new();
    let (worker, peer) = covered_worker(&mut h, "");
    let canary = "covered-ask-canary-1673";
    let root = workspace_secret(&h, "ws-1673-ask", "KEY_1673", canary);
    let get = serde_json::json!({"type": "secret_get", "name": "KEY_1673",
        "workspace_root": root});
    let (client, ask) = live_secret(&mut h, get, &peer);
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let pending = &ask.pending_request_id;
    assert_eq!(
        monitor.host_records().pending_id(pending).unwrap().actor_id,
        format!("pane:{worker}"),
        "the request is the covered worker's"
    );
    monitor
        .approve_pending(pending, crate::broker::gate::ApprovalChoice::Once)
        .unwrap();
    let granted = read_client(client, "covered worker get");
    assert_eq!(granted["status"], "value", "{granted}");
    assert_eq!(granted["value"], canary);
}

/// Under cover, the worker's explicit Deny beats an exact stored allow.
#[test]
fn a_covered_worker_deny_beats_an_exact_stored_allow() {
    let mut h = HostHarness::new();
    let (worker, peer) = covered_worker(&mut h, "'secret.get'");
    let canary = "covered-deny-canary-1673";
    let root = workspace_secret(&h, "ws-1673-deny", "KEY_1673", canary);
    // An exact pane-lifetime row for this pane, written as an unrestricted read
    // of the same secret would be.
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let actor = crate::workspace::secrets::SecretActor {
        kind: crate::broker::ActorType::Pane,
        id: h.app.pane_principal(worker).unwrap().actor_id().to_owned(),
    };
    let scope = crate::workspace::secrets::SecretScope::Workspace {
        id: "ws-1673-deny".to_string(),
        root: crate::platform::path::canonical_or_self(&root),
    };
    let read = || {
        crate::workspace::secrets::read_pane_secret(
            &monitor,
            crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST),
            &actor,
            "KEY_1673",
            &scope,
            &crate::config::config_dir(),
        )
        .unwrap()
    };
    let crate::workspace::secrets::ReadResult::PermissionRequired { pending_id } = read() else {
        panic!("expected a pending request");
    };
    monitor
        .approve_pending(&pending_id, crate::broker::gate::ApprovalChoice::Session)
        .unwrap();
    assert!(
        matches!(read(), crate::workspace::secrets::ReadResult::Value(_)),
        "fixture: the stored allow opens the secret without a posture"
    );
    let reply = send(
        &mut h,
        serde_json::json!({"type": "secret_get", "name": "KEY_1673",
            "workspace_root": root}),
        Some(peer),
    );
    assert_eq!(reply["status"], "denied", "{reply}");
    assert!(!reply.to_string().contains(canary), "{reply}");
}

/// A covered worker's own `agent done` reaches its terminal: the completion
/// flags are set on the worker under the overlay.
#[test]
fn a_covered_workers_agent_done_completes_its_terminal() {
    let mut h = HostHarness::new();
    let (worker, peer) = covered_worker(&mut h, "");
    let reply = send(
        &mut h,
        serde_json::json!({"type": "agent_done", "pane_id": worker,
            "result": "{\"ok\":true}", "summary": "done"}),
        Some(peer),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let terminal = h.app.terminal_incarnation(worker).unwrap();
    assert!(terminal.agent_completed, "the covered terminal is completed");
    assert!(terminal.fleet_result.is_some());
    assert!(terminal.fleet_done_unseen);
}

/// A covered worker that spawns an agent is its parent, and the child
/// inherits the worker's restrictions.
#[test]
fn a_covered_worker_spawn_keeps_its_provenance_and_restrictions() {
    let _mesh = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let (worker, peer) = covered_worker(&mut h, "'tool.secret'");
    let workspace = h.workspace_root();
    let reply = send(
        &mut h,
        serde_json::json!({"type": "agent_spawn", "role": "child", "harness": "script",
            "command": "sleep 30", "cwd": workspace}),
        Some(peer),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let child = reply["pane_id"].as_u64().unwrap();
    let grant = h.app.pane_authority(child).unwrap().grant().clone();
    assert_eq!(grant.parent, Some(worker), "the covered worker is the parent");
    assert_eq!(reply["parent_pane_id"], worker, "{reply}");
    assert_eq!(reply["spawned_by"], "agent:tester", "the worker's agent, as uncovered: {reply}");
    let posture = h.app.pane_ceiling_or_none(child).expect("the child is restricted");
    assert!(
        posture.deny.iter().any(|tool| tool == "tool.secret"),
        "the child inherits the worker's deny: {posture:?}"
    );
}

/// A caller whose context id and window id differ: its question and its
/// plugin tool list are scoped to the context, never the window id.
#[test]
fn a_callers_context_is_its_context_id_never_its_window_id() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let window = h.app.windows.iter().position(|w| w.panes.contains_key(&pane)).unwrap();
    let context = h.app.windows[window].context_id;
    let distinct = h.app.windows.iter().map(|w| w.window_id.max(w.context_id)).max().unwrap() + 100;
    h.app.windows[window].window_id = distinct;
    h.app.next_window_id = h.app.next_window_id.max(distinct + 1);
    assert_ne!(h.app.windows[window].window_id, context);
    let peer = pane_witness(&h, pane);
    let asked = send(
        &mut h,
        serde_json::json!({"type": "needs_you_api", "op": "ask", "payload": {"question": "q"}}),
        Some(peer.clone()),
    );
    assert_eq!(asked["ok"], true, "{asked}");
    assert_eq!(asked["item"]["context_id"], context, "{asked}");
    let tools = send(&mut h, serde_json::json!({"type": "list_plugin_tools"}), Some(peer));
    assert_eq!(tools["context_id"], context, "{tools}");
}

/// A Needs-you continuation or item is read back only by the caller that
/// filed it: `show` and `reconcile` never hand one principal's questions,
/// answers or continuations to another socket caller, whatever filters the
/// payload names.
#[test]
fn needs_you_show_and_reconcile_are_scoped_to_the_asker() {
    let mut h = HostHarness::new();
    let asker = h.add_focused_terminal();
    let other = h.add_focused_terminal();
    let (asker_peer, other_peer) = (pane_witness(&h, asker), pane_witness(&h, other));
    let asked = send(
        &mut h,
        serde_json::json!({"type": "needs_you_api", "op": "ask",
            "payload": {"question": "private?", "session_id": "s-1285"}}),
        Some(asker_peer.clone()),
    );
    let id = asked["id"].as_str().unwrap().to_string();
    let ids = |reply: &serde_json::Value| -> Vec<String> {
        reply["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["id"].as_str().map(str::to_string))
            .collect()
    };
    let reconcile = |pane: u64| {
        serde_json::json!({"type": "needs_you_api", "op": "reconcile",
            "payload": {"pane_id": pane, "session_id": "s-1285"}})
    };
    let show = serde_json::json!({"type": "needs_you_api", "op": "show", "payload": {"id": id}});
    for peer in [Some(other_peer), Some(outside())] {
        let listed = send(&mut h, reconcile(asker), peer.clone());
        assert!(!ids(&listed).contains(&id), "{listed}");
        let unfiltered = send(
            &mut h,
            serde_json::json!({"type": "needs_you_api", "op": "reconcile", "payload": {}}),
            peer.clone(),
        );
        assert!(!ids(&unfiltered).contains(&id), "{unfiltered}");
        let shown = send(&mut h, show.clone(), peer);
        assert_eq!(shown["ok"], false, "{shown}");
        assert!(shown["item"].is_null(), "{shown}");
    }
    let own = send(&mut h, reconcile(asker), Some(asker_peer.clone()));
    assert!(ids(&own).contains(&id), "{own}");
    let shown = send(&mut h, show, Some(asker_peer));
    assert_eq!(shown["ok"], true, "{shown}");
}

/// Codex 3290 r1 P1: a context root moves only for the caller's own context
/// and only once the caller is admitted for it as itself. A pane cannot name
/// another context, an outside process names none, and nothing moves before
/// an approval.
#[test]
fn a_once_set_root_is_spent_by_one_change() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let peer = pane_witness(&h, pane);
    let context = h.app.windows[h.app.active_window].context_id;
    let before = h.app.context_root_for(context);
    let target = tempfile::tempdir().unwrap();
    let set = |context_id: Option<u64>| {
        let mut request = serde_json::json!({"type": "set_context_root", "root": target.path()});
        if let Some(id) = context_id {
            request["context_id"] = serde_json::json!(id);
        }
        request
    };
    let foreign = send(&mut h, set(Some(context + 999)), Some(peer.clone()));
    assert!(foreign["error"].as_str().unwrap_or("").contains("only its own context"), "{foreign}");
    let outside_unnamed = send(&mut h, set(None), Some(outside()));
    assert!(outside_unnamed["error"].as_str().unwrap_or("").contains("permission_denied"), "{outside_unnamed}");
    let outside_named = send(&mut h, set(Some(context)), Some(outside()));
    assert!(outside_named["error"].as_str().unwrap_or("").contains("needs approval"), "{outside_named}");
    let asked = send(&mut h, set(None), Some(peer.clone()));
    assert!(asked["error"].as_str().unwrap_or("").contains("needs approval"), "{asked}");
    assert_eq!(h.app.context_root_for(context), before, "nothing moved before approval");

    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let pending = monitor
        .host_records()
        .pending()
        .into_iter()
        .find(|row| row.tool == "context.set_root" && row.actor_id == format!("pane:{pane}"))
        .expect("the pane's request is pending")
        .pending_request_id;
    monitor
        .approve_pending(&pending, crate::broker::gate::ApprovalChoice::Once)
        .unwrap();
    let applied = send(&mut h, set(None), Some(peer.clone()));
    assert_eq!(applied["context_id"], context, "{applied}");
    assert_eq!(
        h.app.context_root_for(context).map(|p| crate::platform::path::canonical_or_self(&p)),
        Some(crate::platform::path::canonical_or_self(target.path()))
    );
    h.app.set_context_root(before.unwrap(), Some(context));
    let replay = send(&mut h, set(None), Some(peer));
    assert!(
        replay["error"].as_str().unwrap().contains("needs approval"),
        "{replay}"
    );
    assert!(
        monitor.grant_store().records().iter().any(|row| {
            row.target_id == "context.set_root" && row.consumed && row.bound_operation_id.is_some()
        }),
        "one broker-claimed use"
    );
}

/// Codex 3290 r1 P2: a pre-1285 `plexi notify` (its exact wire bytes from
/// `origin/alpha` e4259f67e, a forged pane claim included) reads only the ack
/// byte. The host acks and posts the notification, owned by the kernel-named
/// peer, never by the claimed pane.
#[test]
fn an_older_cli_notify_posts_as_its_peer_and_the_client_reads_the_ack() {
    let mut h = HostHarness::new();
    let sender = h.add_focused_terminal();
    let claimed = h.add_focused_terminal();
    let context = h.app.windows[h.app.active_window].context_id;
    h.app.notifications_enabled = true;
    let before = h.app.pending_notifications.len();
    let line = format!(
        "{{\"type\":\"notify\",\"notify_id\":\"cli:{claimed}:legacy\",\"title\":\"Done\",\"body\":\"\",\"kind\":\"message\",\"options\":[],\"source_context_id\":{context},\"source_pane_id\":{claimed}}}"
    );
    let mut ack = Vec::new();
    crate::app::handle_socket_line_in(
        &crate::config::config_dir(),
        &line,
        &h.ipc_tx,
        Some(&pane_witness(&h, sender)),
        &mut ack,
    );
    h.run_frames(2);
    // The old client's read: one byte, the identity ack.
    assert_eq!(ack.first().copied(), Some(0x06), "{:?}", String::from_utf8_lossy(&ack));
    assert_eq!(h.app.pending_notifications.len(), before + 1, "the notification was posted");
    let posted = h.app.pending_notifications.last().unwrap();
    assert_eq!(posted.dismiss_owner_pane_id, sender, "owned by the peer");
    assert_ne!(posted.dismiss_owner_pane_id, claimed);
}

/// Codex 3290 r1 P2: deferred work keeps the caller it was admitted for. A
/// pane closed after classification subscribes as that closed pane (and is
/// refused), never as an outside process; a secret read for it is withheld.
#[test]
fn deferred_work_keeps_the_admitted_pane_and_refuses_it_once_closed() {
    use crate::host::event_subscriptions::SubscriberAuthority;
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let caller = h.app.classify_socket_peer(Some(&pane_witness(&h, pane)));
    assert!(matches!(caller, SocketCaller::Pane(_)));
    h.app.close_pane_by_id(pane);
    match crate::app::PlexiApp::subscriber_authority(Some(&caller)) {
        SubscriberAuthority::Pane(admitted) => {
            assert!(admitted.current().is_err(), "a closed pane is no longer admitted")
        }
        other => panic!("a closed pane subscribed as {other:?}"),
    }
    assert!(matches!(
        crate::app::PlexiApp::subscriber_authority(None),
        SubscriberAuthority::Sealed
    ));

    let token = crate::rpc::response_file("deferred-secret", "json");
    let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
    crate::rpc::ReplyRegistry::register(token.clone(), server);
    h.app.serve_secret_get(
        "DEFERRED_1285",
        true,
        None,
        &crate::broker::caller::RequestOrigin::Socket(caller),
        &token,
    );
    let reply = read_client(client, &token);
    assert_eq!(reply["status"], "denied", "{reply}");
    assert!(reply.get("value").is_none(), "{reply}");
}

/// The PaneOther cells past the entry: a pane reporting for another pane
/// changes nothing on it.
#[test]
fn own_pane_operations_from_another_pane_reach_no_effect() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = h.add_focused_terminal();
    let peer = pane_witness(&h, caller);
    let state = serde_json::json!({"type": "set_agent_state", "pane_id": target,
        "state": "working", "agent": "claude"});
    let mut ack = Vec::new();
    crate::app::handle_socket_line_in(
        &crate::config::config_dir(),
        &state.to_string(),
        &h.ipc_tx,
        Some(&peer),
        &mut ack,
    );
    h.run_frames(2);
    assert!(
        h.app.terminal_incarnation(target).unwrap().agent.is_none(),
        "another pane's state was set"
    );
    let done = send(
        &mut h,
        serde_json::json!({"type": "agent_done", "pane_id": target, "result": "{}", "summary": "s"}),
        Some(peer.clone()),
    );
    assert_eq!(done["error_code"], "permission_denied", "{done}");
    assert!(!h.app.terminal_incarnation(target).unwrap().agent_completed);
    let asked = send(
        &mut h,
        serde_json::json!({"type": "agent_ask", "pane_id": target, "question": "q"}),
        Some(peer),
    );
    assert_eq!(asked["error_code"], "permission_denied", "{asked}");
}

/// Codex 3290 r1/r3: the dashboard's cancel takes the caller. Another pane's
/// cancel leaves a live run it did not start running; the owning pane's
/// ordinary cancel (the frame `plexi agents-dashboard cancel` sends)
/// finishes it. Follow is checked through the stream in
/// `app::tests::misc_tests::dashboard_follow_stream_serves_only_the_callers_workspace`.
#[test]
fn dashboard_cancel_stops_only_the_callers_own_run() {
    let _experiments = crate::release::set_test_experiments(&[
        crate::release::ReleaseFeature::AgentsDashboard,
        crate::release::ReleaseFeature::AgentMesh,
    ]);
    let mut h = HostHarness::new();
    let owner = h.add_focused_terminal();
    let other = h.add_focused_terminal();
    let root = h.workspace_root();
    h.app.set_context_root(root.clone(), None);
    let host = crate::agent::runs::AgentsCaller::Host { ceiling: Vec::new() };
    let created = crate::agent::runs::handle_request(
        "create_agent",
        &serde_json::json!({"workspace": root, "name": "worker", "grants": ["agents.ping=ask"]}),
        &host,
    );
    assert_eq!(created["ok"], true, "{created}");
    let (owner_peer, other_peer) = (pane_witness(&h, owner), pane_witness(&h, other));
    let started = send(
        &mut h,
        serde_json::json!({"type": "agents_api", "op": "spawn_run",
            "payload": {"workspace": root, "agent": "worker", "admission": "adm-dash"}}),
        Some(owner_peer.clone()),
    );
    assert_eq!(started["ok"], true, "{started}");
    let run = started["run"]["id"].as_str().unwrap().to_string();
    let active = |run: &str| {
        crate::agent::runs::handle_request(
            "show_run",
            &serde_json::json!({"workspace": root, "id": run}),
            &crate::agent::runs::AgentsCaller::Host { ceiling: Vec::new() },
        )["run"]["active"]
            .as_bool()
            .unwrap()
    };
    let cancel = serde_json::json!({"type": "agents_dashboard", "op": "cancel",
        "payload": {"workspace": root, "run": run}});
    let foreign = send(&mut h, cancel.clone(), Some(other_peer));
    assert_eq!(foreign["error_code"], "permission_denied", "{foreign}");
    assert!(active(&run), "another pane's cancel stopped the run");
    let own = send(&mut h, cancel, Some(owner_peer));
    assert_eq!(own["ok"], true, "{own}");
    assert!(!active(&run), "the owner's cancel left the run running");
}

/// Stint 1716 slice 2b: `list` and `open` name a workspace, and the caller is
/// bound to it before the host reads or opens anything. A pane serves only
/// its own context's workspace, an outside process only one it was approved
/// for (one use), and a caller the host cannot identify is refused.
#[test]
fn dashboard_list_and_open_are_bound_to_the_requested_workspace() {
    let _on =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentsDashboard]);
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let root = h.workspace_root();
    h.app.set_context_root(root.clone(), None);
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(elsewhere.path().join(".plexi")).unwrap();
    let host = crate::agent::runs::AgentsCaller::Host { ceiling: Vec::new() };
    for (workspace, name) in [(root.as_path(), "own-1716"), (elsewhere.path(), "foreign-1716")] {
        let created = crate::agent::runs::handle_request(
            "create_agent",
            &serde_json::json!({"workspace": workspace, "name": name}),
            &host,
        );
        assert_eq!(created["ok"], true, "{created}");
    }
    let list = |h: &mut HostHarness, workspace: &std::path::Path, peer: Option<PeerWitness>| {
        send(
            h,
            serde_json::json!({"type": "agents_dashboard", "op": "list",
                "payload": {"workspace": workspace}}),
            peer,
        )
    };

    let peer = pane_witness(&h, pane);
    let own = list(&mut h, &root, Some(peer.clone()));
    assert_eq!(own["ok"], true, "{own}");
    assert!(own.to_string().contains("own-1716"), "{own}");
    let foreign = list(&mut h, elsewhere.path(), Some(peer.clone()));
    assert_eq!(foreign["error_code"], "permission_denied", "{foreign}");
    assert!(!foreign.to_string().contains("foreign-1716"), "leaked: {foreign}");
    let panes = h.app.windows[0].panes.len();
    let opened = send(
        &mut h,
        serde_json::json!({"type": "agents_dashboard", "op": "open",
            "payload": {"workspace": elsewhere.path()}}),
        Some(peer),
    );
    assert_eq!(opened["error_code"], "permission_denied", "{opened}");
    assert_eq!(h.app.windows[0].panes.len(), panes, "a pane opened on a foreign workspace");

    let unknown = Some(witness(std::process::id(), AncestryEnd::LookupFailed));
    let blind = list(&mut h, &root, unknown);
    assert_eq!(blind["error_code"], "permission_denied", "{blind}");

    let outside_list = |h: &mut HostHarness| list(h, elsewhere.path(), Some(outside()));
    let asked = outside_list(&mut h);
    assert_eq!(asked["error_code"], "permission_denied", "{asked}");
    assert!(!asked.to_string().contains("foreign-1716"), "leaked: {asked}");
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let ask = monitor
        .host_records()
        .pending()
        .into_iter()
        .find(|p| p.actor_id == crate::broker::principal::EXTERNAL_ID)
        .expect("the outside read is filed for approval");
    monitor
        .approve_pending(&ask.pending_request_id, crate::broker::gate::ApprovalChoice::Once)
        .unwrap();
    let approved = outside_list(&mut h);
    assert_eq!(approved["ok"], true, "{approved}");
    assert!(approved.to_string().contains("foreign-1716"), "{approved}");
    let again = outside_list(&mut h);
    assert_eq!(again["error_code"], "permission_denied", "one approval is one read: {again}");
}

/// Stint 1716 slice 2b: a dashboard permit asks again at each read. A pane's
/// stops covering when its scope moves; an outside process's one-use claim
/// stops when its grant is revoked.
#[test]
fn a_dashboard_permit_stops_covering_after_a_scope_move_or_a_revoke() {
    let _on =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentsDashboard]);
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let root = h.workspace_root();
    h.app.set_context_root(root.clone(), None);
    let text = root.to_string_lossy().to_string();
    let caller = h.app.classify_socket_peer(Some(&pane_witness(&h, pane)));
    let permit = h.app.admit_dashboard_workspace(&caller, &text).unwrap();
    assert_eq!(crate::host::command_view::read(&permit).unwrap()["ok"], true);
    let live = h.app.pane_authority(pane).unwrap();
    live.publish_scope(root.join("moved"));
    let moved = crate::host::command_view::read(&permit).unwrap_err();
    assert!(moved.contains("scope changed"), "{moved}");

    let outside_caller = h.app.classify_socket_peer(Some(&outside()));
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let approve = |choice| {
        let ask = monitor
            .host_records()
            .pending()
            .into_iter()
            .find(|p| p.actor_id == crate::broker::principal::EXTERNAL_ID)
            .expect("the outside read is filed for approval");
        monitor.approve_pending(&ask.pending_request_id, choice).unwrap();
    };
    let refused = h.app.admit_dashboard_workspace(&outside_caller, &text).unwrap_err();
    assert_eq!(refused.code, "permission_denied");
    approve(crate::broker::gate::ApprovalChoice::Once);
    let permit = h.app.admit_dashboard_workspace(&outside_caller, &text).unwrap();
    assert!(permit.recheck().is_ok(), "the claimed once row covers its own use");
    let claimed = monitor.grant_store().records().to_vec();
    assert_eq!(claimed.len(), 1, "{claimed:?}");
    assert!(monitor.revoke_grant_id(&claimed[0].grant_id).unwrap());
    let revoked = crate::host::command_view::read(&permit).unwrap_err();
    assert!(revoked.contains("no longer allowed"), "{revoked}");
}

/// Codex 3331 r1: the workspace is resolved once at admission. A symlink
/// retargeted after admission does not change what the permit serves.
#[test]
fn a_dashboard_permit_serves_the_workspace_resolved_at_admission() {
    let _on =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentsDashboard]);
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let root = h.workspace_root();
    h.app.set_context_root(root.clone(), None);
    let elsewhere = tempfile::tempdir().unwrap();
    let links = tempfile::tempdir().unwrap();
    let link = links.path().join("ws");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    let caller = h.app.classify_socket_peer(Some(&pane_witness(&h, pane)));
    let permit = h
        .app
        .admit_dashboard_workspace(&caller, &link.to_string_lossy())
        .unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
    assert_eq!(permit.workspace(), root.canonicalize().unwrap());
    assert!(h
        .app
        .admit_dashboard_workspace(&caller, &link.to_string_lossy())
        .is_err());
}

/// Codex 3331 r1: `open` reuses only a dashboard already showing the
/// requested workspace.
#[test]
fn opening_a_dashboard_never_returns_another_workspaces_pane() {
    let _on = crate::release::set_test_experiments(&[
        crate::release::ReleaseFeature::AgentsDashboard,
        crate::release::ReleaseFeature::Assistant,
    ]);
    let mut h = HostHarness::new();
    h.add_focused_terminal();
    let a = h.workspace_root();
    let b = tempfile::tempdir().unwrap();
    let in_b = h.app.open_command_view(b.path()).unwrap();
    h.run_frames(2);
    let in_a = h.app.open_command_view(&a).unwrap();
    h.run_frames(2);
    assert_ne!(in_b, in_a, "B's pane was returned for A");
    let panes = h.app.windows[0].panes.len();
    for _ in 0..2 {
        assert_eq!(h.app.open_command_view(b.path()).unwrap(), in_b);
        assert_eq!(h.app.open_command_view(&a).unwrap(), in_a);
    }
    h.run_frames(2);
    assert_eq!(h.app.windows[0].panes.len(), panes, "a reopen made a duplicate");
}

/// Codex 3331 r2: the card for an outside dashboard read offers exactly Allow
/// once and Deny, and the broker refuses a remembered choice outright.
#[test]
fn an_outside_dashboard_read_card_offers_only_once_and_deny() {
    let _on =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentsDashboard]);
    let mut h = HostHarness::new();
    h.add_focused_terminal();
    let root = h.workspace_root();
    h.app.set_context_root(root.clone(), None);
    let caller = h.app.classify_socket_peer(Some(&outside()));
    h.app
        .admit_dashboard_workspace(&caller, &root.to_string_lossy())
        .unwrap_err();
    h.run_frames(3);
    let options: Vec<Vec<String>> = h
        .app
        .attention_queue
        .items
        .iter()
        .filter(|item| {
            matches!(&item.source, crate::app::attention_queue::QueueSource::BrokerPending { .. })
                && item.ask.as_ref().is_some_and(|ask| {
                    matches!(ask.scopes.as_slice(), [crate::broker::ask::Scope::Read { .. }])
                })
        })
        .map(|item| item.options.iter().map(|o| o.key.clone()).collect())
        .collect();
    assert_eq!(options, vec![vec!["allow_once".to_string(), "deny".to_string()]]);
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let ask = monitor
        .host_records()
        .pending()
        .into_iter()
        .find(|p| p.actor_id == crate::broker::principal::EXTERNAL_ID)
        .unwrap();
    for choice in [
        crate::broker::gate::ApprovalChoice::Session,
        crate::broker::gate::ApprovalChoice::Always,
    ] {
        assert!(monitor.approve_pending(&ask.pending_request_id, choice).is_err());
    }
}

/// Design 1285 section 4, condition 3: with the dashboard experiment off,
/// both raw host entries refuse: the list request and the follow stream.
#[test]
fn the_dashboard_experiment_gates_both_raw_host_entries() {
    let _none = crate::release::set_test_experiments(&[]);
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let root = h.workspace_root();
    h.app.set_context_root(root.clone(), None);
    let peer = pane_witness(&h, pane);
    let caller = h.app.classify_socket_peer(Some(&peer));
    let listed = send(
        &mut h,
        serde_json::json!({"type": "agents_dashboard", "op": "list",
            "payload": {"workspace": root}}),
        Some(peer.clone()),
    );
    assert_eq!(listed["error_code"], "experiment_disabled", "{listed}");
    assert!(listed.get("runs").is_none() && listed.get("needs_you").is_none(), "{listed}");
    let follow = h
        .app
        .admit_dashboard_workspace(&caller, &root.to_string_lossy())
        .unwrap_err();
    assert_eq!(follow.code, "experiment_disabled");

    drop(_none);
    let _on =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentsDashboard]);
    let listed = send(
        &mut h,
        serde_json::json!({"type": "agents_dashboard", "op": "list",
            "payload": {"workspace": root}}),
        Some(peer),
    );
    assert_eq!(listed["ok"], true, "{listed}");
    assert!(h.app.admit_dashboard_workspace(&caller, &root.to_string_lossy()).is_ok());
}

/// Codex 3290 r3 B1: an explicit context or window scope the host cannot
/// resolve (an outside caller) is refused and posts nothing; it is never
/// widened to global. An unscoped notify from outside still posts.
#[test]
fn an_explicit_notify_scope_the_host_cannot_resolve_is_refused_not_widened() {
    let mut h = HostHarness::new();
    h.app.notifications_enabled = true;
    let before = h.app.pending_notifications.len();
    for scope in ["context", "window"] {
        let reply = send(
            &mut h,
            serde_json::json!({"type": "notify", "notify_id": format!("n-{scope}"),
                "title": "private", "body": "", "kind": "message", "options": [],
                "scope": scope}),
            Some(outside()),
        );
        assert_eq!(reply["error_code"], "scope_unresolvable", "{scope}: {reply}");
    }
    assert_eq!(h.app.pending_notifications.len(), before, "a refused notify was posted");
    let mut ack = Vec::new();
    crate::app::handle_socket_line_in(
        &crate::config::config_dir(),
        &serde_json::json!({"type": "notify", "notify_id": "n-unscoped", "title": "t",
            "body": "", "kind": "message", "options": []})
        .to_string(),
        &h.ipc_tx,
        Some(&outside()),
        &mut ack,
    );
    h.run_frames(2);
    assert_eq!(h.app.pending_notifications.len(), before + 1, "an unscoped notify posts");
}

/// Codex 3290 r3 B2: a pane whose shell start time could not be read at
/// spawn is still that pane's caller (read again lazily, matched by pid
/// while unreadable, as alpha did); it never becomes an outside process.
/// A walk that cannot be completed still drives panes (operator requests,
/// as alpha allowed) and is refused anything protected.
#[test]
fn a_pane_shell_without_a_recorded_start_is_still_its_pane() {
    let mut h = HostHarness::new();
    for late_read_fails in [false, true] {
        let pane = h.add_focused_terminal();
        let shell = h.shell_pid(pane);
        h.app
            .windows
            .iter_mut()
            .find_map(|w| w.panes.get_mut(&pane))
            .and_then(|p| p.as_terminal_mut())
            .unwrap()
            .forget_shell_start_for_test(late_read_fails);
        // With the late read failing too, the live shell matches by pid, as
        // on alpha; with it succeeding, by pid and start.
        let caller = h.app.classify_socket_peer(Some(&PeerWitness::for_live_pids(&[shell])));
        assert!(
            matches!(caller, SocketCaller::Pane(ref found) if found.terminal_pane == pane),
            "late_read_fails={late_read_fails}: {caller:?}"
        );
    }

    let caller = h.add_focused_terminal();
    let target = h.add_focused_terminal();
    h.app
        .windows
        .iter_mut()
        .find_map(|window| window.panes.get_mut(&caller))
        .and_then(|pane| pane.as_terminal_mut())
        .unwrap()
        .forget_shell_start_for_test(true);
    let peer = pane_witness(&h, caller);
    let refusal = send(
        &mut h,
        serde_json::json!({"type": "agent_done", "pane_id": target, "result": "{}", "summary": "s"}),
        Some(peer),
    );
    assert_eq!(refusal["error_code"], "permission_denied", "{refusal}");
    assert_eq!(
        refusal["error"],
        format!("pane {caller} cannot act as pane {target}")
    );
    assert!(!h.app.terminal_incarnation(target).unwrap().agent_completed);

    let incomplete = Some(witness(std::process::id(), AncestryEnd::LookupFailed));
    let listed = send(&mut h, serde_json::json!({"type": "list_panes"}), incomplete.clone());
    assert!(listed.get("error_code").is_none(), "an operator request is served: {listed}");
    let secret = send(
        &mut h,
        serde_json::json!({"type": "pane_secret_list", "context": "1"}),
        incomplete,
    );
    assert_eq!(secret["error_code"], "permission_denied", "{secret}");
}

/// Codex 3290 r3 B5: `host stop` in alpha's exact frame, from a caller the
/// host cannot identify, and with a legacy identity claim, is served: an
/// older client must never read a policy refusal (it would kill the host).
#[test]
fn an_older_host_stop_is_served_to_any_same_user_caller() {
    // Alpha's `host stop` frame names its reply token (`request_on_stream`).
    for frame in [
        serde_json::json!({"type": "shutdown",
            "response_file": crate::rpc::response_file("host-stop", "json")}),
        serde_json::json!({"type": "shutdown", "peer_ancestry": [],
            "response_file": crate::rpc::response_file("host-stop", "json")}),
    ] {
        let mut h = HostHarness::new();
        let mut ack = Vec::new();
        crate::app::handle_socket_line_in(
            &crate::config::config_dir(),
            &frame.to_string(),
            &h.ipc_tx,
            None,
            &mut ack,
        );
        h.run_frames(1);
        assert!(
            !String::from_utf8_lossy(&ack).contains("error_code"),
            "{frame}: {}",
            String::from_utf8_lossy(&ack)
        );
        assert!(
            h.app.quit_coordinator.stop_reply().is_some(),
            "{frame}: stop was not served"
        );
    }
}

/// Codex 3290 r3 B6: an older short-lived client (here `pane rename`) that
/// exits before its credential is read reaches the host with no witness. Its
/// identity-independent request is still applied, as on alpha; only
/// protected requests need an identified caller.
#[test]
fn a_short_lived_clients_identity_independent_request_is_applied() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let mut ack = Vec::new();
    crate::app::handle_socket_line_in(
        &crate::config::config_dir(),
        &serde_json::json!({"type": "set_pane_title", "pane_id": pane, "name": "renamed-1285"})
            .to_string(),
        &h.ipc_tx,
        None,
        &mut ack,
    );
    h.run_frames(2);
    let name = h.app.terminal_incarnation(pane).and_then(|t| t.name.clone());
    assert_eq!(name.as_deref(), Some("renamed-1285"));
}

/// Stint 2123: `config_open` opens the scope's config.toml in the text
/// editor beside the calling terminal, the Cmd+, route. The global file lies
/// outside the context root, which `file_open` would refuse.
#[test]
fn config_open_opens_each_scope_in_the_text_editor_and_reuses_it() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let peer = pane_witness(&h, caller);
    let open = |h: &mut HostHarness, scope: &str| {
        send(
            h,
            serde_json::json!({"type": "config_open", "scope": scope}),
            Some(peer.clone()),
        )
    };
    let editor_for = |h: &HostHarness, reply: &serde_json::Value| {
        let path = std::path::PathBuf::from(reply["path"].as_str().expect("path"));
        let pane = h
            .app
            .find_open_text_editor_pane_any_window(&path)
            .expect("a text editor holds the config");
        assert_eq!(reply["pane_id"], pane, "{reply}");
        path.canonicalize().unwrap()
    };
    let global = crate::config::config_path();
    let root = h.workspace_root();

    // No workspace yet: --workspace is refused, the default is global.
    let refused = open(&mut h, "workspace");
    assert_eq!(refused["error_code"], "not_in_workspace", "{refused}");
    let effective = open(&mut h, "effective");
    assert_eq!(effective["status"], "opened", "{effective}");
    assert_eq!(editor_for(&h, &effective), global.canonicalize().unwrap());

    let panes = h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>();
    let again = open(&mut h, "global");
    assert_eq!(again["status"], "reused", "{again}");
    assert_eq!(again["pane_id"], effective["pane_id"], "{again}");
    assert_eq!(
        h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>(),
        panes,
        "a second open focuses the editor instead of stacking one"
    );

    let workspace_config = crate::config::ensure_workspace_config_file(&root)
        .canonicalize()
        .unwrap();
    for scope in ["workspace", "effective"] {
        h.app.pane_navigate(caller);
        let reply = open(&mut h, scope);
        assert!(
            matches!(reply["status"].as_str(), Some("opened" | "reused")),
            "{scope}: {reply}"
        );
        assert_eq!(editor_for(&h, &reply), workspace_config, "{scope}");
    }
}

/// Only a shell in a terminal pane may ask: an outside process is refused
/// and nothing opens. The Assistant's Pi is pinned in
/// `assistant::pi_rpc_proof`, where its process can be bound.
#[test]
fn config_open_refuses_an_outside_process() {
    let mut h = HostHarness::new();
    h.add_focused_terminal();
    let panes = |h: &HostHarness| h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>();
    let before = panes(&h);
    let reply = send(
        &mut h,
        serde_json::json!({"type": "config_open", "scope": "global"}),
        Some(outside()),
    );
    assert_eq!(reply["error_code"], "caller_not_terminal", "{reply}");
    assert_eq!(panes(&h), before);
}
