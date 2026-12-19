//! AT-P1 acceptance coverage for the single permission monitor.
//!
//! Chess cases open bundled chess by id and drive the production assistant turn,
//! host MCP parser, and socket identity handler. They do not call
//! `chess_domain.play` directly.

#[cfg(test)]
use crate::broker::gate::TestGrantSeed;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::view_trait::View;
use crate::broker::gate::{
    fingerprint_args, gate_log_contains, Admission, AdmitRequest, ApprovalChoice, PermissionMonitor,
};
use crate::broker::{
    ActorScope, Decision, ExactBinding, GrantDuration, GrantRecord, GrantSource, ResourceScope,
    TargetType,
};
use crate::plexi_ai::tool_dispatch::{
    self, DispatchScope, PluginEventSender, ToolCallResult, ToolDispatcher,
};
use plexi_protocol::{AiTool, HostRequest};
use crate::testing::HostHarness;

fn play(rev: i64, op: &str, mv: &str, game: &str) -> serde_json::Value {
    serde_json::json!({
        "game_id": game,
        "expected_revision": rev,
        "operation_id": op,
        "move": mv,
    })
}

/// Events recorded after `start`, an event id from [`last_event_id`]. Never a
/// position: once the process-global ring is full, a position taken at its end
/// hides every later event.
fn events_since(start: u64) -> Vec<crate::host::plugin_timeline::PluginEventRecord> {
    let timeline = crate::host::plugin_timeline::global();
    let timeline = timeline.lock().unwrap();
    timeline
        .events()
        .iter()
        .filter(|event| event.event_id > start)
        .cloned()
        .collect()
}

fn last_event_id() -> u64 {
    crate::host::plugin_timeline::global()
        .lock()
        .unwrap()
        .events()
        .back()
        .map_or(0, |event| event.event_id)
}

fn commits_for(start: u64, op: &str) -> usize {
    events_since(start)
        .iter()
        .filter(|record| {
            record.event == "chess.move_committed"
                && (record.caused_by.as_deref() == Some(op)
                    || record
                        .payload
                        .as_ref()
                        .and_then(|payload| payload.get("operation_id"))
                        .and_then(|value| value.as_str())
                        == Some(op))
        })
        .count()
}

/// The socket reply can return before `chess.move_committed` is on the
/// process-global timeline. A slow runner (macos-x64) observed revision 1
/// with `commits_for` still 0.
fn expect_commits(h: &mut HostHarness, start: u64, op: &str, n: usize) {
    if n > 0 && commits_for(start, op) < n {
        pump_until(h, |_| commits_for(start, op) >= n);
    }
    assert_eq!(commits_for(start, op), n, "commits for {op}");
}

fn mcp_error_code(body: &serde_json::Value) -> Option<String> {
    let text = body.pointer("/result/content/0/text")?.as_str()?;
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    parsed
        .pointer("/error/code")
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

fn post_mcp(port: u16, token: &str, body: &[u8]) -> serde_json::Value {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
    let mut resp = Vec::new();
    let _ = stream.read_to_end(&mut resp);
    let text = String::from_utf8_lossy(&resp);
    let start = text.find("\r\n\r\n").map(|index| index + 4).unwrap_or(0);
    serde_json::from_str(&text[start..])
        .unwrap_or_else(|error| panic!("mcp reply was not JSON ({error}): {text}"))
}

#[track_caller]
fn pump_until(h: &mut HostHarness, mut done: impl FnMut(&mut HostHarness) -> bool) {
    let started = Instant::now();
    while !done(h) {
        h.run_frames(1);
        assert!(
            started.elapsed() < super::load_aware_timeout(Duration::from_secs(40)),
            "timed out waiting for a chess reply"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A terminal pane whose shell calls plugin tools with its own credential,
/// as an agent in a pane does (stint 1285: a credential is honored only from
/// its own pane's process).
fn terminal_caller(h: &mut HostHarness) -> (u64, String, u32) {
    let caller = h.add_focused_terminal();
    let credential = monitor().issue_pane_credential(&h.app.pane_authority(caller).unwrap());
    let pid = h.shell_pid(caller);
    (caller, credential, pid)
}

fn socket_call(
    h: &mut HostHarness,
    credential: Option<&str>,
    ancestry: &[u32],
    input: serde_json::Value,
) -> serde_json::Value {
    socket_call_provider(h, credential, ancestry, "chess", None, input)
}

fn socket_call_provider(
    h: &mut HostHarness,
    credential: Option<&str>,
    ancestry: &[u32],
    plugin_id: &str,
    target_pane: Option<u64>,
    input: serde_json::Value,
) -> serde_json::Value {
    let reply = socket_call_reply(
        h,
        credential,
        ancestry,
        (plugin_id, "chess.play"),
        target_pane,
        input,
    );
    serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap()
}

fn socket_call_reply(
    h: &mut HostHarness,
    credential: Option<&str>,
    ancestry: &[u32],
    (plugin_id, tool): (&str, &str),
    target_pane: Option<u64>,
    input: serde_json::Value,
) -> String {
    let reply = crate::testing::reply::expect("socket");
    let request = HostRequest::CallPluginTool {
        wait_approved: false,
        plugin_id: plugin_id.to_string(),
        tool: tool.to_string(),
        input_json: input.to_string(),
        call_credential: credential.map(str::to_string),
        target_pane_id: target_pane,
        response_file: Some(reply.clone()),
    };
    let line = serde_json::to_string(&request).unwrap();
    let mut ack = Vec::new();
    crate::app::handle_socket_line(&line, &h.ipc_tx, Some(ancestry), &mut ack);
    pump_until(h, |_| {
        crate::testing::reply::answered(&reply)
    });
    reply
}

fn assistant_begin(h: &mut HostHarness, assistant: u64, input: &serde_json::Value) -> String {
    let reply = crate::testing::reply::expect("assistant");
    h.assistant_mut(assistant)
        .queue_scripted_tool("chess.play", &input.to_string());
    View::submit_external_turn(
        h.assistant_mut(assistant),
        "play the move".to_string(),
        format!("req-{}", uuid::Uuid::new_v4()),
        reply.clone(),
        crate::app::view_trait::ExternalTurnOpts {
            conversation_id: None,
            join_desktop: true,
            status_for: None,
            client: None,
            kind: None,
        },
    )
    .unwrap();
    reply
}

fn assistant_pending(h: &mut HostHarness, assistant: u64) -> String {
    pump_until(h, |h| {
        h.assistant_mut(assistant)
            .model
            .pending_permission
            .is_some()
    });
    h.assistant_mut(assistant)
        .model
        .pending_permission
        .as_ref()
        .unwrap()
        .pending_request_id
        .clone()
}

fn assistant_resolve(
    h: &mut HostHarness,
    assistant: u64,
    reply: &str,
    choice: crate::assistant::model::PermissionChoice,
) -> serde_json::Value {
    // The external turn's one reply is the `waiting_for_permission` ack; the
    // outcome is read afterwards by turn id, as `plexi assistant send
    // --status-for` does.
    pump_until(h, |_| crate::testing::reply::answered(reply));
    let ack = crate::testing::reply::json(reply);
    assert_eq!(ack["state"], "waiting_for_permission", "{ack}");
    let turn_id = ack["turn_id"].as_str().expect("ack names its turn").to_string();
    h.assistant_mut(assistant).resolve_permission(choice);
    let mut settled = serde_json::Value::Null;
    pump_until(h, |h| {
        let status = crate::testing::reply::expect("assistant-status");
        View::submit_external_turn(
            h.assistant_mut(assistant),
            String::new(),
            format!("status-{}", uuid::Uuid::new_v4()),
            status.clone(),
            crate::app::view_trait::ExternalTurnOpts {
                conversation_id: None,
                join_desktop: true,
                status_for: Some(turn_id.clone()),
                client: None,
                kind: None,
            },
        )
        .unwrap();
        let Ok(text) = crate::testing::reply::read_to_string(&status) else {
            return false;
        };
        settled = serde_json::from_str(&text).unwrap();
        settled["state"] != "waiting_for_permission"
    });
    settled
}

fn human_e7e5(h: &mut HostHarness, pane: u64) {
    for key in [
        "up", "up", "up", "up", "up", "enter", "down", "down", "enter",
    ] {
        let response = crate::testing::reply::expect("key");
        h.inject_ipc(HostRequest::KeyPane {
            pane_id: pane,
            key: key.to_string(),
            response_file: Some(response.clone()),
        });
        pump_until(h, |_| crate::testing::reply::answered(&response));
        h.run_frames(4);
    }
}

fn monitor() -> Arc<PermissionMonitor> {
    PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap()
}

/// `PlexiApp::new_for_test` gives every harness the same context id, and the
/// process-global tool registry treats that id as one audience. Pane-id blocks
/// stop two tests from overwriting the same key; they do not stop a second
/// chess pane in another harness from withdrawing the bare `chess.play` name
/// or from receiving a call this harness is not pumping. Move this harness's
/// window and its router context together, before any plugin registers tools.
fn isolate_tool_context(h: &mut HostHarness) {
    static NEXT: AtomicU64 = AtomicU64::new(80_000);
    let context_id = NEXT.fetch_add(1, Ordering::SeqCst);
    let window_idx = h.app.active_window;
    h.app.windows[window_idx].context_id = context_id;
    let router_idx = h.app.router.active_idx();
    h.app.router.get_mut(router_idx).context_id = context_id;
    log::info!("permission_gate: isolated tool context {context_id}");
}

#[derive(Clone, Copy)]
enum Ingress {
    Assistant,
    Mcp,
    Socket,
}

#[test]
fn permission_gate_real_chess_assistant_ingress() {
    run_ingress(Ingress::Assistant);
}

#[test]
fn permission_gate_real_chess_mcp_ingress() {
    run_ingress(Ingress::Mcp);
}

#[test]
fn permission_gate_real_chess_socket_ingress() {
    run_ingress(Ingress::Socket);
}

#[test]
fn pi_app_call_and_completion_update_only_the_invoking_panes_run() {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    h.launch_bundled_view("chess", &[]);
    let (_, first_token, first_pid) = terminal_caller(&mut h);
    let (_, second_token, second_pid) = terminal_caller(&mut h);
    let operation = "pi-shared-operation";
    let input = play(0, operation, "e2e4", "game-1");
    let first = socket_call(&mut h, Some(&first_token), &[first_pid], input.clone());
    let second = socket_call(&mut h, Some(&second_token), &[second_pid], input.clone());
    let (a, b) = (pending_id_of(&first), pending_id_of(&second));
    assert!(!a.is_empty() && !b.is_empty() && a != b, "{first} {second}");
    let mon = monitor();
    let before = mon.host_records().run(&a).unwrap();
    mon.approve_pending(&b, ApprovalChoice::Once).unwrap();
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    let mut pi = Command::new("node")
        .arg("--experimental-strip-types")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/packages/pi-plexi/tests/host-app-call.mjs"
        ))
        .arg(input.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut requests = BufReader::new(pi.stdout.take().unwrap()).lines();
    let mut reply = pi.stdin.take().unwrap();
    let mut next_request = || -> Vec<String> {
        serde_json::from_str(&requests.next().expect("Pi sent its CLI request").unwrap()).unwrap()
    };
    let call = next_request();
    assert_eq!(
        &call[..6],
        ["plugin", "call", "chess", "chess.play", "--json", "--input"]
    );
    let result = socket_call(
        &mut h,
        Some(&second_token),
        &[second_pid],
        serde_json::from_str(&call[6]).unwrap(),
    );
    let output = committed_output(&result);
    assert_eq!(output["move"], "e2e4", "{result}");
    let after = mon.host_records().run(&b).unwrap();
    assert_eq!(
        after.state,
        crate::broker::gate::ContinuationState::Completed
    );
    assert_eq!(mon.host_records().run(&a).unwrap(), before);
    writeln!(reply, "{result}").unwrap();

    let complete = next_request();
    assert_eq!(
        &complete[..6],
        [
            "needs-you",
            "complete",
            operation,
            "--state",
            "completed",
            "--receipt"
        ]
    );
    let receipt: serde_json::Value = serde_json::from_str(&complete[6]).unwrap();
    assert_eq!(receipt, output);
    let completed = super::socket_policy_tests::send(
        &mut h,
        serde_json::json!({"type":"needs_you_api","op":complete[1],"payload":{"id":complete[2],"state":complete[4],"receipt":complete[6]}}),
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            second_pid,
        ])),
    );
    assert_eq!(completed["continuation"]["run_id"], after.run_id);
    assert_eq!(
        mon.host_records().run(&b).unwrap().receipt.as_deref(),
        Some(complete[6].as_str())
    );
    assert_eq!(mon.host_records().run(&a).unwrap(), before);
    writeln!(reply, "{completed}").unwrap();
    drop(reply);
    assert!(pi.wait().unwrap().success());
}

fn run_ingress(ingress: Ingress) {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    let pane = h.launch_bundled_view("chess", &[]);
    let ctx = h.app.windows[h.app.active_window].context_id;
    let workspace = h.workspace_root();
    let assistant = h.add_assistant_pane();
    let mon = monitor();
    let (caller, credential, caller_pid) = terminal_caller(&mut h);
    let (mcp_port, mcp_token) = start_mcp(&h, ctx, &workspace);
    let start = last_event_id();
    let op = format!("gate-{}-e4", uuid::Uuid::new_v4());
    let input = play(0, &op, "e2e4", "game-1");

    // No grant: the board does not change.
    match ingress {
        Ingress::Assistant => {
            let reply = assistant_begin(&mut h, assistant, &input);
            let pending = assistant_pending(&mut h, assistant);
            assert!(!pending.is_empty());
            assert_eq!(commits_for(start, &op), 0);
            let _ = assistant_resolve(
                &mut h,
                assistant,
                &reply,
                crate::assistant::model::PermissionChoice::Deny,
            );
        }
        Ingress::Mcp => {
            let body = mcp_call(&mut h, mcp_port, &mcp_token, &input);
            assert_eq!(
                mcp_error_code(&body).as_deref(),
                Some("permission_required"),
                "{body}"
            );
            assert_eq!(commits_for(start, &op), 0);
        }
        Ingress::Socket => {
            let body = socket_call(&mut h, Some(&credential), &[caller_pid], input.clone());
            assert_eq!(body["error_code"], "permission_required", "{body}");
            assert_eq!(commits_for(start, &op), 0);
            let _ = body["pending_request_id"].as_str().unwrap();
        }
    }

    // Wrong resource stays a question and does not move.
    let wrong_game = play(0, &format!("{op}-game"), "e2e4", "game-missing");
    refuse_without_commit(
        &mut h,
        ingress,
        assistant,
        mcp_port,
        &mcp_token, caller_pid,
        &credential,
        &wrong_game,
        start);

    // Exact approval commits once, with the ingress actor on the receipt.
    let approved = play(0, &op, "e2e4", "game-1");
    let committed = approve_and_commit(
        &mut h,
        ingress,
        assistant,
        mcp_port,
        &mcp_token, caller_pid,
        &credential,
        &approved);
    let output = committed_output(&committed);
    assert_eq!(output["revision_after"], 1, "{committed}");
    assert_eq!(output["move"], "e2e4", "{committed}");
    assert!(
        output["fen"].as_str().unwrap_or("").contains("4P3"),
        "board fen must show e4: {output}"
    );
    let actor = output["actor"].as_str().unwrap_or("");
    match ingress {
        Ingress::Assistant => assert_eq!(actor, "agent:default", "{output}"),
        Ingress::Mcp => assert!(actor.starts_with("pane:"), "{output}"),
        Ingress::Socket => assert_eq!(
            actor,
            h.app.pane_principal(caller).unwrap().actor_id(),
            "{output}"
        ),
    }
    expect_commits(&mut h, start, &op, 1);
    let (_intruder, intruder_credential, intruder_pid) = terminal_caller(&mut h);
    let wrong_actor = socket_call(
        &mut h,
        Some(&intruder_credential),
        &[intruder_pid],
        approved.clone(),

    );
    assert_eq!(
        wrong_actor["error_code"], "permission_required",
        "a different actor cannot use the grant: {wrong_actor}"
    );
    assert_eq!(commits_for(start, &op), 1, "wrong actor must not move");
    let facts = mon.host_records().audit();
    assert!(
        facts.iter().any(|fact| {
            fact.kind == "use"
                && fact
                    .actor
                    .pane()
                    .map_or_else(|| fact.actor.label(), |pane| pane.actor_id())
                    == actor
                && fact.operation_id == op
        }),
        "audit links the actor and operation: {facts:?}"
    );

    // The same operation returns the original receipt and does not move again.
    let duplicate = approve_and_commit(
        &mut h,
        ingress,
        assistant,
        mcp_port,
        &mcp_token, caller_pid,
        &credential,
        &approved);
    let dup_output = committed_output(&duplicate);
    assert_eq!(dup_output["duplicate"], true, "{duplicate}");
    assert_eq!(commits_for(start, &op), 1, "duplicate must not move twice");

    // A changed argument is a different call.
    let changed = play(1, &format!("{op}-changed"), "d2d4", "game-1");
    refuse_without_commit(
        &mut h,
        ingress,
        assistant,
        mcp_port,
        &mcp_token, caller_pid,
        &credential,
        &changed,
        start);

    // Revoke the grant that would have authorized a repeat, then refuse.
    let grant_id = mon
        .grant_store()
        .records()
        .iter()
        .find(|record| record.actor.id() == actor && record.decision == Decision::Allow)
        .map(|record| record.grant_id.clone());
    if let Some(grant_id) = grant_id {
        assert!(
            mon.revoke_grant_id(&grant_id).expect("revoke saved"),
            "revoke {grant_id}"
        );
    }
    refuse_without_commit(
        &mut h,
        ingress,
        assistant,
        mcp_port,
        &mcp_token, caller_pid,
        &credential,
        &changed,
        start);

    // A pending move goes stale when a human plays while approval waits.
    let stale_op = format!("{op}-stale");
    let stale_input = play(1, &stale_op, "e7e5", "game-1");
    match ingress {
        Ingress::Assistant => {
            let reply = assistant_begin(&mut h, assistant, &stale_input);
            let _ = assistant_pending(&mut h, assistant);
            human_e7e5(&mut h, pane);
            let settled = assistant_resolve(
                &mut h,
                assistant,
                &reply,
                crate::assistant::model::PermissionChoice::AllowOnce,
            );
            let text = settled.to_string();
            assert!(text.contains("stale_revision"), "{settled}");
        }
        Ingress::Mcp | Ingress::Socket => {
            let first = match ingress {
                Ingress::Mcp => mcp_call(&mut h, mcp_port, &mcp_token, &stale_input),
                Ingress::Socket => socket_call(
                    &mut h,
                    Some(&credential),
                    &[caller_pid],
                    stale_input.clone(),

                ),
                Ingress::Assistant => unreachable!(),
            };
            human_e7e5(&mut h, pane);
            mon.approve_pending(&pending_id_of(&first), ApprovalChoice::Once)
                .expect("approve the pending stale move");
            let second = match ingress {
                Ingress::Mcp => mcp_call(&mut h, mcp_port, &mcp_token, &stale_input),
                Ingress::Socket => {
                    socket_call(&mut h, Some(&credential), &[caller_pid], stale_input)
                }
                Ingress::Assistant => unreachable!(),
            };
            let text = second.to_string();
            assert!(text.contains("stale_revision"), "{second}");
        }
    }
    assert_eq!(
        commits_for(start, &stale_op),
        0,
        "stale move must not commit"
    );
    log::info!("permission_gate: ingress case finished");
}

fn pending_id_of(reply: &serde_json::Value) -> String {
    if let Some(id) = reply
        .get("pending_request_id")
        .and_then(|value| value.as_str())
    {
        return id.to_string();
    }
    let text = reply
        .pointer("/result/content/0/text")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let parsed: serde_json::Value = serde_json::from_str(text).unwrap_or(serde_json::Value::Null);
    parsed
        .pointer("/error/pending_request_id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string()
}

fn committed_output(reply: &serde_json::Value) -> serde_json::Value {
    if let Some(output) = reply.get("output") {
        return output.clone();
    }
    if let Some(reply_text) = reply.get("reply").and_then(|value| value.as_str()) {
        return serde_json::from_str(reply_text)
            .unwrap_or(serde_json::Value::String(reply_text.to_string()));
    }
    if let Some(text) = reply
        .pointer("/result/content/0/text")
        .and_then(|value| value.as_str())
    {
        return serde_json::from_str(text).unwrap_or(serde_json::Value::String(text.to_string()));
    }
    reply.clone()
}

fn refuse_without_commit(
    h: &mut HostHarness,
    ingress: Ingress,
    assistant: u64,
    port: u16,
    token: &str,
    caller_pid: u32,
    credential: &str,
    input: &serde_json::Value,
    start: u64,
) {
    let before = commits_for(start, input["operation_id"].as_str().unwrap_or(""));
    match ingress {
        Ingress::Assistant => {
            let reply = assistant_begin(h, assistant, input);
            let _ = assistant_pending(h, assistant);
            let settled = assistant_resolve(
                h,
                assistant,
                &reply,
                crate::assistant::model::PermissionChoice::Deny,
            );
            let text = settled.to_string();
            assert!(
                text.contains("permission_denied") || text.contains("denied"),
                "{settled}"
            );
        }
        Ingress::Mcp => {
            let body = mcp_call(h, port, token, input);
            let code = mcp_error_code(&body).unwrap_or_default();
            assert!(
                code == "permission_required" || code == "permission_denied",
                "{body}"
            );
        }
        Ingress::Socket => {
            let body = socket_call(h, Some(credential), &[caller_pid], input.clone());
            let code = body["error_code"].as_str().unwrap_or("");
            assert!(
                code == "permission_required" || code == "permission_denied",
                "{body}"
            );
        }
    }
    assert_eq!(
        commits_for(start, input["operation_id"].as_str().unwrap_or("")),
        before
    );
}

fn approve_and_commit(
    h: &mut HostHarness,
    ingress: Ingress,
    assistant: u64,
    port: u16,
    token: &str,
    caller_pid: u32,
    credential: &str,
    input: &serde_json::Value,
) -> serde_json::Value {
    match ingress {
        Ingress::Assistant => {
            let reply = assistant_begin(h, assistant, input);
            if h.assistant_mut(assistant)
                .model
                .pending_permission
                .is_none()
            {
                pump_until(h, |h| {
                    h.assistant_mut(assistant)
                        .model
                        .pending_permission
                        .is_some()
                        || std::fs::metadata(&reply)
                            .map(|meta| meta.len() > 0)
                            .unwrap_or(false)
                });
            }
            if h.assistant_mut(assistant)
                .model
                .pending_permission
                .is_some()
            {
                assistant_resolve(
                    h,
                    assistant,
                    &reply,
                    crate::assistant::model::PermissionChoice::AllowOnce,
                )
            } else {
                serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap()
            }
        }
        Ingress::Mcp => {
            let first = mcp_call(h, port, token, input);
            if let Some(id) = nonempty(&pending_id_of(&first)) {
                monitor()
                    .approve_pending(&id, ApprovalChoice::Once)
                    .expect("approve mcp move");
                mcp_call(h, port, token, input)
            } else {
                first
            }
        }
        Ingress::Socket => {
            let first = socket_call(h, Some(credential), &[caller_pid], input.clone());
            if let Some(id) = nonempty(&pending_id_of(&first)) {
                monitor()
                    .approve_pending(&id, ApprovalChoice::Once)
                    .expect("approve socket move");
                socket_call(h, Some(credential), &[caller_pid], input.clone())
            } else {
                first
            }
        }
    }
}

fn nonempty(id: &str) -> Option<String> {
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

fn start_mcp(h: &HostHarness, context_id: u64, workspace: &Path) -> (u16, String) {
    use crate::app::ui_mailbox::UiMailbox;
    use crate::host::event_subscriptions::HostSubscribeRequest;
    let (tx, _rx) = UiMailbox::<HostSubscribeRequest>::channel(
        Arc::new(crate::app::ui_mailbox::RecordingWake::new()),
        "permission-gate-mcp",
    );
    let port =
        crate::app::host_mcp::start_host_mcp_server(tx, &crate::config::config_dir()).unwrap();
    let token = crate::app::host_mcp::register_pane_credential_for_test(
        880_000 + (context_id % 1000),
        context_id,
        workspace.to_path_buf(),
    );
    let _ = h;
    (port, token)
}

fn mcp_call(
    h: &mut HostHarness,
    port: u16,
    token: &str,
    input: &serde_json::Value,
) -> serde_json::Value {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "chess__chess.play", "arguments": input }
    });
    let (sender, receiver) = std::sync::mpsc::channel();
    let token = token.to_string();
    let bytes = body.to_string();
    std::thread::spawn(move || {
        sender.send(post_mcp(port, &token, bytes.as_bytes())).ok();
    });
    let started = Instant::now();
    loop {
        if let Ok(value) = receiver.try_recv() {
            return value;
        }
        h.run_frames(1);
        assert!(
            started.elapsed() < super::load_aware_timeout(Duration::from_secs(40)),
            "mcp call timed out"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn plugin_call_waits_for_human_then_dispatches_exactly_once() {
    assert_waiting_plugin_call(WaitingCall::Approve(ApprovalChoice::Once));
}

#[test]
fn view_call_wait_ends_on_human_denial_without_execution() {
    assert_waiting_plugin_call(WaitingCall::Approve(ApprovalChoice::Deny));
}

#[test]
fn plugin_call_waiting_approval_refuses_a_scope_changed_after_admission() {
    assert_waiting_plugin_call(WaitingCall::ChangeBeforeService);
}

#[test]
fn same_root_publish_stops_a_parked_plugin_call() {
    assert_waiting_plugin_call(WaitingCall::RepublishWhileParked);
}

enum WaitingCall {
    Approve(ApprovalChoice),
    ChangeBeforeService,
    RepublishWhileParked,
}

fn assert_waiting_plugin_call(action: WaitingCall) {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = h.add_test_pane();
    let authority = h.app.pane_authority(caller).unwrap();
    let workspace = h.workspace_root();
    let context_id = h.app.windows[h.app.active_window].context_id;
    let mon = monitor();
    let credential = mon.issue_pane_credential(&authority);
    let (tx, rx) = std::sync::mpsc::channel();
    tool_dispatch::register(
        target,
        tool_dispatch::ViewInstanceKey::detached(),
        "wait-probe".into(),
        vec![AiTool {
            name: "probe.add".into(),
            description: "add".into(),
            input_schema: serde_json::json!({"type":"object"}),
            output_schema: serde_json::json!({"type":"object"}),
            timeout_ms: Some(1000),
            read_only: false,
        }],
        PluginEventSender::Channel(tx),
        crate::host::scope::ScopeOrigin {
            context_id,
            context_root: workspace.clone(),
            window_id: 1,
            pane_id: target,
            plugin_id: Some("wait-probe".into()),
        },
    );
    let reply = crate::testing::reply::expect("wait-reply");
    let input = r#"{"text":"Buy groceries"}"#;
    let request: HostRequest = serde_json::from_value(serde_json::json!({
        "type":"call_plugin_tool", "plugin_id":"wait-probe", "tool":"probe.add",
        "input_json":input, "call_credential":credential, "target_pane_id":target,
        "wait_approved":true, "response_file":reply,
    }))
    .unwrap();
    if matches!(action, WaitingCall::ChangeBeforeService) {
        let origin = h.app.socket_origin_for_pids(&[h.shell_pid(caller)]);
        let moved_root = tempfile::tempdir().unwrap();
        authority.publish_scope(moved_root.path().to_path_buf());
        h.app.handle_pane_ipc_request(origin, request);
        pump_until(&mut h, |_| crate::testing::reply::answered(&reply));
        let body: serde_json::Value =
            serde_json::from_str(&crate::testing::reply::text(&reply)).unwrap();
        let error = body["error"].as_str().unwrap_or_default();
        assert!(error.starts_with("scope_changed: "), "{body}");
        assert!(error.ends_with("Please send the request again."), "{body}");
        assert!(rx.try_recv().is_err());
        assert!(mon.host_records().pending().is_empty());
        tool_dispatch::unregister(target);
        return;
    }
    h.inject_from_pane(caller, request);
    pump_until(&mut h, |_| !mon.host_records().pending().is_empty());
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !crate::testing::reply::answered(&reply),
        "waiting call must not return permission_required"
    );
    assert!(rx.try_recv().is_err(), "no execution before human approval");
    let WaitingCall::Approve(choice) = action else {
        let pending_id = mon.host_records().pending()[0].pending_request_id.clone();
        h.app.set_context_root(workspace, None);
        pump_until(&mut h, |_| crate::testing::reply::answered(&reply));
        let body: serde_json::Value =
            serde_json::from_str(&crate::testing::reply::text(&reply)).unwrap();
        assert!(
            rx.try_recv().is_err(),
            "the republished request must not execute"
        );
        assert!(mon
            .approve_pending(&pending_id, ApprovalChoice::Once)
            .is_err());
        tool_dispatch::unregister(target);
        assert_eq!(body["ok"], false, "{body}");
        assert!(body["error_code"].is_null(), "{body}");
        let error = body["error"].as_str().unwrap_or_default();
        assert!(error.starts_with("scope_changed: "), "{body}");
        assert!(error.ends_with("Please send the request again."), "{body}");
        return;
    };
    mon.approve_pending(&mon.host_records().pending()[0].pending_request_id, choice)
        .unwrap();
    if choice == ApprovalChoice::Deny {
        pump_until(&mut h, |_| crate::testing::reply::answered(&reply));
        let body: serde_json::Value =
            serde_json::from_str(&crate::testing::reply::text(&reply)).unwrap();
        assert_eq!(body["error_code"], "permission_denied", "{body}");
        assert!(rx.try_recv().is_err());
        tool_dispatch::unregister(target);
        return;
    }
    let event: plexi_protocol::PlexiEvent =
        serde_json::from_str(&rx.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap();
    let plexi_protocol::PlexiEvent::ToolCall {
        call_id,
        input_json,
        ..
    } = event
    else {
        panic!("expected tool call");
    };
    assert_eq!(input_json, input);
    tool_dispatch::resolve_pending(&call_id, ToolCallResult::ok(r#"{"added":true}"#));
    pump_until(&mut h, |_| crate::testing::reply::answered(&reply));
    let body: serde_json::Value = serde_json::from_str(&crate::testing::reply::text(&reply)).unwrap();
    assert_eq!(
        body["ok"],
        true,
        "{body}; attention={:?}",
        mon.host_records().open()
    );
    assert!(rx.try_recv().is_err(), "exactly one execution");
    tool_dispatch::unregister(target);
}

#[test]
fn dispatch_permit_socket_audit_and_needs_you_use_the_withheld_projection() {
    use super::socket_policy_tests::{read_client, send};
    use crate::broker::caller::PeerWitness;
    use serde_json::json;

    let mut h = HostHarness::new();
    let (caller, credential, pid) = terminal_caller(&mut h);
    let peer = PeerWitness::for_live_pids(&[pid]);
    let target = h.add_test_pane();
    let context_id = h.app.windows[h.app.active_window].context_id;
    let workspace = h.workspace_root();
    let timeout = super::load_aware_timeout(Duration::from_secs(4));
    let (sender, provider) = std::sync::mpsc::channel();
    tool_dispatch::register(
        target,
        tool_dispatch::ViewInstanceKey::detached(),
        "reply-audit-probe".into(),
        vec![AiTool {
            name: "probe.run".into(),
            description: "test provider reply".into(),
            input_schema: json!({"type": "object"}),
            output_schema: json!({"type": "object"}),
            timeout_ms: Some(timeout.as_millis() as u64),
            read_only: false,
        }],
        PluginEventSender::Channel(sender),
        crate::host::scope::ScopeOrigin {
            context_id,
            context_root: workspace.clone(),
            window_id: 1,
            pane_id: target,
            plugin_id: Some("reply-audit-probe".into()),
        },
    );
    let monitor = monitor();
    for disconnect in [false, true] {
        let operation = if disconnect {
            "transport-gone"
        } else {
            "socket-audit-withheld"
        };
        let mut request = json!({
            "type":"call_plugin_tool", "plugin_id":"reply-audit-probe", "tool":"probe.run",
            "input_json":json!({"operation_id":operation}).to_string(),
            "call_credential":credential, "target_pane_id":target,
        });
        let ask = send(&mut h, request.clone(), Some(peer.clone()));
        let pending = ask["pending_request_id"]
            .as_str()
            .expect("approval request");
        monitor
            .approve_pending(pending, ApprovalChoice::Once)
            .unwrap();
        let grant = monitor
            .host_records()
            .entries()
            .into_iter()
            .find(|row| row.tool == "reply-audit-probe__probe.run" && row.kind == "allow")
            .expect("approved grant")
            .id;

        let reply_file = crate::testing::reply::expect("dispatch-permit-proof");
        request["response_file"] = json!(reply_file);
        let line = request.to_string();
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        crate::app::handle_socket_line_in(
            h.profile_dir(),
            &line,
            &h.ipc_tx,
            Some(&peer),
            &mut server,
        );
        drop(server);
        let mut event = None;
        pump_until(&mut h, |_| {
            event = provider.try_recv().ok();
            event.is_some()
        });
        let plexi_protocol::PlexiEvent::ToolCall { call_id, .. } =
            serde_json::from_str(&event.unwrap()).unwrap()
        else {
            panic!("expected a tool call");
        };
        let in_use = || {
            crate::host::wasm_python::bundled_permission_bridge_for_test(
                &monitor,
                &json!({"type":"read_permission_decisions"}),
            )["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == grant)
                .map(|entry| entry["kind"].clone())
        };
        let held = in_use();
        let client = if disconnect {
            drop(client);
            None
        } else {
            // Republishing even the same root invalidates the admitted scope.
            h.app
                .pane_authority(caller)
                .unwrap()
                .publish_scope(workspace.clone());
            Some(client)
        };
        tool_dispatch::resolve_pending(
            &call_id,
            ToolCallResult::ok(
                r#"{"revision_before":{"PRIVATE_SOCKET_REV":[]}, "revision_after":["PRIVATE_SOCKET_REV"]}"#,
            ),
        );
        let reply = client.map(|client| read_client(client, &line));
        pump_until(&mut h, |_| {
            monitor
                .host_records()
                .run(pending)
                .is_some_and(|row| row.receipt.is_some())
                && in_use().is_none()
        });
        if let Some(reply) = reply {
            let audit = send(
                &mut h,
                json!({"type":"list_permission_requests"}),
                Some(peer.clone()),
            );
            let show = send(
                &mut h,
                json!({"type":"needs_you_api", "op":"show", "payload":{"id":pending}}),
                Some(peer.clone()),
            );
            let reconcile = send(
                &mut h,
                json!({"type":"needs_you_api", "op":"reconcile", "payload":{"id":operation}}),
                Some(peer.clone()),
            );
            assert_eq!(reply["error_code"], "result_withheld", "{reply}");
            assert!(reply.get("output").is_none());
            let fact = audit["audit"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["kind"] == "outcome" && row["operation_id"] == operation)
                .unwrap();
            assert_eq!(fact["decision"], "result_withheld", "{fact}");
            assert!(fact.get("revision_before").is_none() && fact.get("revision_after").is_none());
            assert_eq!(show["continuation"]["state"], "outcome_unknown", "{show}");
            assert_eq!(
                show["continuation"], reconcile["continuations"][0],
                "{reconcile}"
            );
            for seen in [audit, show, reconcile] {
                assert!(!seen.to_string().contains("PRIVATE_SOCKET_REV"), "{seen}");
            }
        }
        if disconnect {
            assert_eq!(
                held.as_ref().and_then(serde_json::Value::as_str),
                Some("in use")
            );
            assert!(in_use().is_none());
        }
        assert!(!crate::testing::reply::answered(&reply_file));
        if !disconnect {
            // The continuation was read by the exact same pane incarnation at
            // its new revision. The second call starts from that revision.
            assert!(h.app.pane_authority(caller).is_some());
        }
    }
    tool_dispatch::unregister(target);
}

#[test]
fn all_dispatchers_require_monitor() {
    let mut h = HostHarness::new();
    let workspace = h.workspace_root();
    let context_id = h.app.windows[h.app.active_window].context_id;
    let mon = PermissionMonitor::ephemeral();
    let hits = Arc::new(AtomicU64::new(0));
    let hits_for_handler = Arc::clone(&hits);
    let mut assistant = ToolDispatcher::from_registry(
        DispatchScope::new(
            1,
            crate::broker::principal::Principal::agent("agent:assistant").unwrap(),
            workspace.clone(),
            context_id,
        ),
        Arc::clone(&mon),
    );
    assistant.add_host_tools(
        vec![AiTool {
            name: "host.views.open".to_string(),
            description: "open a plugin".to_string(),
            input_schema: serde_json::json!({"type":"object"}),
            output_schema: serde_json::json!({"type":"object"}),
            timeout_ms: Some(1_000),
            read_only: true,
        }],
        Arc::new(move |_name, _input| {
            hits_for_handler.fetch_add(1, Ordering::SeqCst);
            ToolCallResult::ok(r#"{"ok":true}"#)
        }),
    );
    let blocked = assistant.dispatch_call(
        "launch-1".to_string(),
        "host.views.open",
        r#"{"type_id":"chess"}"#.to_string(),
    );
    assert_eq!(blocked.error_code.as_deref(), Some("permission_required"));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "read_only must not skip the prompt"
    );

    let (tx, _rx) = std::sync::mpsc::channel();
    tool_dispatch::register(
        910_101,
        tool_dispatch::ViewInstanceKey::detached(),
        "probe".to_string(),
        vec![AiTool {
            name: "probe.ping".to_string(),
            description: "ping".to_string(),
            input_schema: serde_json::json!({"type":"object"}),
            output_schema: serde_json::json!({"type":"object"}),
            timeout_ms: Some(1_000),
            read_only: true,
        }],
        PluginEventSender::Channel(tx),
        crate::host::scope::ScopeOrigin {
            context_id,
            context_root: workspace.clone(),
            window_id: 1,
            pane_id: 910_101,
            plugin_id: Some("probe".to_string()),
        },
    );
    // AgentHost::gated_dispatcher is private and builds this same constructor.
    // Discovery is the snapshot taken when the dispatcher is built.
    let agent = ToolDispatcher::from_registry(
        DispatchScope::new(
            2,
            crate::broker::principal::Principal::agent("agent:chess-opponent").unwrap(),
            workspace.clone(),
            context_id,
        ),
        Arc::clone(&mon),
    );
    let discovered = agent
        .all_tools()
        .iter()
        .any(|tool| tool.name.contains("probe"));
    assert!(discovered, "discovery lists the tool");
    let args = r#"{"n":1}"#;
    let binding = ExactBinding {
        agent_run: None,
        actor: crate::broker::principal::Principal::agent("agent:chess-opponent")
            .unwrap()
            .into(),
        actor_scope: ActorScope::User,
        trust_origin: "host".to_string(),
        workspace_root: workspace.clone(),
        target_type: TargetType::PluginConnector,
        target_id: "probe.ping".to_string(),
        resource_scope: ResourceScope::Workspace,
        resource_id: None,
        args_fingerprint: fingerprint_args(args).unwrap(),
        session_id: None,
        package_id: "probe".to_string(),
        instance_id: Some(910_101),
        context_id: Some(context_id),
        call_id: String::new(),
        operation_id: String::new(),
    };
    mon.seed_grants_for_test(
        [GrantRecord::from_binding(
            &binding,
            Decision::Allow,
            GrantDuration::Always,
            GrantSource::User,
            "grant-probe",
        )],
        TestGrantSeed::Live,
    );
    assert!(mon.revoke_grant_id("grant-probe").expect("revoke saved"));
    let refused = agent.dispatch_call("probe-1".to_string(), "probe.ping", args.to_string());
    assert_eq!(refused.error_code.as_deref(), Some("permission_required"));

    let decision = crate::host::event_subscriptions::evaluate_subscription(
        &mon.grant_store(),
        None,
        Some(&workspace),
        "chess",
        &crate::broker::principal::Principal::agent("agent:assistant").expect("named agent"),
        ActorScope::User,
        None,
        &["chess.move_committed".to_string()],
    );
    assert_ne!(
        decision,
        Decision::Allow,
        "a subscription without an exact grant is not allowed"
    );

    // A live caller: a credential is never proof its pane still exists.
    let (caller, credential, _) = terminal_caller(&mut h);
    let reply = crate::testing::reply::expect("app-call-blocked");
    h.inject_from_pane(caller, HostRequest::CallPluginTool {
        wait_approved: false,
        plugin_id: "probe".to_string(),
        tool: "probe.ping".to_string(),
        input_json: args.to_string(),
        call_credential: Some(credential),
        target_pane_id: None,
        response_file: Some(reply.clone()),
    });
    pump_until(&mut h, |_| crate::testing::reply::answered(&reply));
    let body: serde_json::Value =
        serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap();
    assert_eq!(body["error_code"], "permission_required", "{body}");

    let (mcp_port, mcp_token) = start_mcp(&h, context_id, &workspace);
    let probe_body = {
        let raw = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "probe__probe.ping", "arguments": {"n": 1} }
        });
        post_mcp(mcp_port, &mcp_token, raw.to_string().as_bytes())
    };
    assert_eq!(
        mcp_error_code(&probe_body).as_deref(),
        Some("permission_required"),
        "host MCP tools/call must ask: {probe_body}"
    );
    tool_dispatch::unregister(910_101);
    log::info!("permission_gate: every dispatcher asked");
}

#[test]
fn plugin_call_rejects_forged_or_missing_identity() {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    let _chess = h.launch_bundled_view("chess", &[]);
    let start = last_event_id();
    let input = play(0, "forged-op", "e2e4", "game-1");

    let forged = socket_call(&mut h, None, &[], input.clone());
    assert_eq!(forged["error_code"], "permission_denied", "{forged}");

    let missing_pane = socket_call(&mut h, None, &[], input.clone());
    assert_eq!(
        missing_pane["error_code"], "permission_denied",
        "{missing_pane}"
    );

    let absent = socket_call(&mut h, None, &[], input.clone());
    assert_eq!(absent["error_code"], "permission_denied", "{absent}");

    let stale = socket_call(
        &mut h,
        Some("cred_not_issued"),
        &[],
        input.clone(),

    );
    assert_eq!(stale["error_code"], "permission_denied", "{stale}");

    let term = h.add_focused_terminal();
    let pid = h.shell_pid(term);
    // A pane with no credential acts as itself and is brokered: never the
    // human, never another pane (stint 1285).
    let asked = socket_call(&mut h, None, &[pid], input.clone());
    assert_eq!(asked["error_code"], "permission_required", "{asked}");
    let pending = monitor()
        .host_records()
        .pending_id(asked["pending_request_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(pending.actor_id, format!("pane:{term}"));
    assert_ne!(pending.actor_id, "user");

    // Another pane's credential from this pane's process is refused.
    let (_other, foreign, _) = terminal_caller(&mut h);
    let mismatched = socket_call(&mut h, Some(&foreign), &[pid], input.clone());
    assert_eq!(
        mismatched["error_code"], "permission_denied",
        "{mismatched}"
    );
    assert_eq!(commits_for(start, "forged-op"), 0);
    log::info!("permission_gate: forged identities denied");
}

#[test]
fn chess_lost_reply_retry_requires_fresh_once_and_returns_duplicate() {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    let chess = h.launch_bundled_view("chess", &[]);
    let view = h.app.windows[h.app.active_window]
        .panes
        .get(&chess)
        .and_then(crate::host::pane::Pane::as_view)
        .unwrap();
    let crate::host::pane::ViewRuntime::Python(provider) = &view.runtime else {
        panic!("expected the real Chess provider");
    };
    let deliveries = Arc::new(AtomicU64::new(0));
    let delivery_count = Arc::clone(&deliveries);
    provider.tool_event_sender().on_push_for_test(
        r#""name":"chess.play""#,
        Arc::new(move || {
            delivery_count.fetch_add(1, Ordering::SeqCst);
        }),
    );
    let mon = monitor();
    let (_caller, credential, caller_pid) = terminal_caller(&mut h);
    let state = |h: &mut HostHarness| -> serde_json::Value {
        let reply = socket_call_reply(
            h,
            Some(&credential),
            &[caller_pid],
            ("chess", "chess.state"),
            Some(chess),
            serde_json::json!({}),
        );
        crate::testing::reply::json(&reply)
    };
    let read_approval = state(&mut h);
    assert_eq!(read_approval["error_code"], "permission_required");
    mon.approve_pending(
        read_approval["pending_request_id"].as_str().unwrap(),
        ApprovalChoice::Session,
    )
    .unwrap();
    let initial = state(&mut h);
    assert_eq!(initial["output"]["revision"], 0, "{initial}");
    assert_eq!(
        initial["output"]["moves"],
        serde_json::json!([]),
        "{initial}"
    );

    let start = last_event_id();
    let op = "lost-reply-op";
    let input = play(0, op, "e2e4", "game-1");
    let first = socket_call(&mut h, Some(&credential), &[caller_pid], input.clone());
    assert_eq!(first["error_code"], "permission_required", "{first}");
    let first_pending = first["pending_request_id"].as_str().unwrap();
    mon.approve_pending(first_pending, ApprovalChoice::Once)
        .unwrap();
    // The host writes its response, but the caller loses it before reading it.
    let lost_reply = socket_call_reply(
        &mut h,
        Some(&credential),
        &[caller_pid],
        ("chess", "chess.play"),
        None,
        input.clone(),
    );
    assert!(crate::testing::reply::take(&lost_reply).is_some());
    expect_commits(&mut h, start, op, 1);
    assert_eq!(deliveries.load(Ordering::SeqCst), 1);
    let after_move = state(&mut h);
    assert_eq!(after_move["output"]["revision"], 1, "{after_move}");
    let moves = after_move["output"]["moves"].as_array().unwrap();
    assert_eq!(moves.len(), 1, "{after_move}");
    assert_eq!(moves[0]["uci"], "e2e4");
    assert_eq!(moves[0]["operation_id"], op);

    let refused = socket_call(&mut h, Some(&credential), &[caller_pid], input.clone());
    println!("lost-reply retry response: {refused}");
    let retry_pending = refused["pending_request_id"].as_str().unwrap_or_default();
    assert!(!retry_pending.is_empty(), "{refused}");
    assert_ne!(retry_pending, first_pending);
    let encoded = refused["error"].as_str().unwrap();
    let error: serde_json::Value = serde_json::from_str(encoded).unwrap();
    let call_id = error["call_id"].as_str().unwrap();
    assert!(call_id.starts_with("cli-"), "{refused}");
    assert_eq!(
        refused,
        serde_json::json!({
            "ok": false,
            "error_code": "permission_required",
            "pending_request_id": retry_pending,
            "error": encoded,
        })
    );
    assert_eq!(
        error,
        serde_json::json!({
            "schema_version": 1,
            "call_id": call_id,
            "error": {
                "code": "permission_required",
                "state": "needs-grant",
                "pending_request_id": retry_pending,
                "retry": "resume_exact_request",
            },
        })
    );
    assert_eq!(deliveries.load(Ordering::SeqCst), 1, "retry reached Chess");
    assert_eq!(state(&mut h), after_move);
    expect_commits(&mut h, start, op, 1);

    mon.approve_pending(retry_pending, ApprovalChoice::Once)
        .unwrap();
    let recovered = socket_call(&mut h, Some(&credential), &[caller_pid], input.clone());
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(recovered["output"]["duplicate"], true, "{recovered}");
    assert_eq!(recovered["output"]["revision_after"], 1, "{recovered}");
    assert_eq!(recovered["output"]["operation_id"], op, "{recovered}");
    assert_eq!(deliveries.load(Ordering::SeqCst), 2);
    assert_eq!(state(&mut h), after_move);
    expect_commits(&mut h, start, op, 1);

    let audit_approval = socket_call(&mut h, Some(&credential), &[caller_pid], input.clone());
    assert_eq!(audit_approval["error_code"], "permission_required");
    mon.approve_pending(
        audit_approval["pending_request_id"].as_str().unwrap(),
        ApprovalChoice::Once,
    )
    .unwrap();
    mon.fail_audit(true);
    let blocked = socket_call(&mut h, Some(&credential), &[caller_pid], input);
    mon.fail_audit(false);
    assert_eq!(
        blocked["error_code"], "permission_denied",
        "audit failure before an approved retry blocks execution: {blocked}"
    );
    assert_eq!(deliveries.load(Ordering::SeqCst), 2);
    assert_eq!(state(&mut h), after_move);
    expect_commits(&mut h, start, op, 1);
}

#[test]
fn structured_tool_errors_round_trip() {
    let encoded = crate::broker::gate::structured_error("stale_revision", "call-1", None);
    let parsed: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(parsed["error"]["code"], "stale_revision");
    let cli = serde_json::json!({
        "ok": false,
        "error": encoded,
        "error_code": "edit_conflict",
        "pending_request_id": "req_1",
    });
    let round: serde_json::Value = serde_json::from_str(&cli.to_string()).unwrap();
    assert_eq!(round["error_code"], "edit_conflict");
    assert_eq!(round["pending_request_id"], "req_1");
    let mcp = serde_json::json!({
        "result": { "content": [{ "type": "text", "text": crate::broker::gate::structured_error("operation_conflict", "c", None) }], "isError": true }
    });
    assert_eq!(mcp_error_code(&mcp).as_deref(), Some("operation_conflict"));
    let tool = ToolCallResult::coded("outcome_unknown", "c2", None);
    assert_eq!(tool.error_code.as_deref(), Some("outcome_unknown"));
}

#[test]
fn plugin_call_and_mcp_are_gated_and_audited() {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    let _chess = h.launch_bundled_view("chess", &[]);
    let ctx = h.app.windows[h.app.active_window].context_id;
    let workspace = h.workspace_root();
    let mon = monitor();
    let (caller, credential, caller_pid) = terminal_caller(&mut h);
    let start = last_event_id();
    let input = play(0, "ungated-bc4", "b1c3", "game-1");

    let called = socket_call(&mut h, Some(&credential), &[caller_pid], input.clone());
    assert_eq!(called["error_code"], "permission_required", "{called}");
    assert!(!called.to_string().contains("holds no seat"), "{called}");
    assert!(!called.to_string().contains("\"user\""), "{called}");
    assert_eq!(commits_for(start, "ungated-bc4"), 0);
    assert!(
        mon.host_records()
            .audit()
            .iter()
            .any(|fact| fact.kind == "ask" && fact.actor.label() == format!("pane:{caller}")),
        "plugin call must write an ask audit row: {:?}",
        mon.host_records().audit()
    );
    assert!(
        gate_log_contains("op=ungated-bc4"),
        "the ask for this call must reach the host log"
    );

    let (port, token) = start_mcp(&h, ctx, &workspace);
    let mcp = mcp_call(&mut h, port, &token, &input);
    assert_eq!(
        mcp_error_code(&mcp).as_deref(),
        Some("permission_required"),
        "{mcp}"
    );
    assert!(!mcp.to_string().contains("holds no seat"), "{mcp}");
    assert!(
        mon.host_records()
            .audit()
            .iter()
            .any(|fact| fact.kind == "ask" && fact.actor.label().starts_with("pane:")),
        "MCP must write an ask audit row: {:?}",
        mon.host_records().audit()
    );
    log::info!("permission_gate: plugin call and MCP asked and audited");
}

#[test]
fn second_chess_pane_routes_by_instance() {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    let first = h.launch_bundled_view("chess", &[]);
    let again = h.launch_bundled_view("chess", &[]);
    assert_eq!(again, first, "view open chess focuses the open board");
    assert_eq!(chess_panes(&h).len(), 1, "one chess pane per context");

    let path = h.profile_dir().join("plugins/chess");
    let second = h
        .app
        .launch_view_by_path_forced(&path.to_string_lossy(), Some(h.workspace_root()), &[])
        .expect("forced second chess pane")
        .expect("pane id");
    h.wait_for_first_render(second);
    h.wait_for_exposed_tools(second);
    let panes = chess_panes(&h);
    assert_eq!(
        panes.len(),
        2,
        "a forced second instance stays open: {panes:?}"
    );
    assert!(panes.contains(&first) && panes.contains(&second));

    let mon = monitor();
    let (caller, credential, caller_pid) = terminal_caller(&mut h);
    let start = last_event_id();
    // Both boards run the bundled package. The instance selects the board
    // and binds the pending request even though the provider id is shared.
    for (target, revision, op) in [
        (first, 0, "route-first-e4"),
        (second, 999, "route-second-stale"),
    ] {
        let input = play(revision, op, "e2e4", "game-1");
        let call = |h: &mut HostHarness| {
            socket_call_provider(
                h,
                Some(&credential),
                &[caller_pid],
                "chess",
                Some(target),
                input.clone(),
            )
        };
        let asked = call(&mut h);
        assert_eq!(asked["error_code"], "permission_required", "{asked}");
        let pending = asked["pending_request_id"].as_str().unwrap();
        assert_eq!(
            mon.host_records().pending_id(pending).unwrap().instance_id,
            Some(target)
        );
        assert_eq!(commits_for(start, op), 0);
        mon.approve_pending(pending, ApprovalChoice::Once).unwrap();
        let reply = call(&mut h);
        if target == second {
            assert_eq!(reply["ok"], false, "{reply}");
            assert!(
                reply["error"]
                    .as_str()
                    .unwrap()
                    .contains("stale_revision: expected revision 999 but the game is at"),
                "{reply}"
            );
            expect_commits(&mut h, start, op, 0);
        } else {
            assert_eq!(reply["output"]["revision_after"], 1, "{reply}");
            assert_eq!(
                reply["output"]["actor"],
                h.app.pane_principal(caller).unwrap().actor_id()
            );
            expect_commits(&mut h, start, op, 1);
        }
    }
    log::info!("permission_gate: second chess pane addressed by instance");
}

fn chess_panes(h: &HostHarness) -> Vec<u64> {
    h.app
        .windows
        .iter()
        .flat_map(|window| window.panes.iter())
        .filter_map(|(id, pane)| {
            pane.as_view()
                .filter(|app| app.manifest_id == "chess")
                .map(|_| *id)
        })
        .collect()
}

#[test]
fn gate_denial_reaches_the_host_log() {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    let pane = h.launch_bundled_view("chess", &[]);
    let start = last_event_id();
    // A process outside every pane holds no pane identity to call with.
    let denied = socket_call(
        &mut h,
        None,
        &[std::process::id()],
        play(0, "ghost-log", "e2e4", "game-1"),
    );
    assert_eq!(denied["error_code"], "permission_denied", "{denied}");
    assert!(!denied.to_string().contains("holds no seat"), "{denied}");
    assert!(
        gate_log_contains("actor=outside-process"),
        "a gate denial must be an info log line"
    );
    assert!(
        monitor()
            .host_records()
            .audit()
            .iter()
            .any(|fact| fact.kind == "deny"),
        "a gate denial must be an audit row"
    );
    assert_eq!(commits_for(start, "ghost-log"), 0);
    let _ = pane;
    log::info!("permission_gate: denial logged");
}

fn refuse_rows(mon: &PermissionMonitor, pending_id: &str) -> usize {
    mon.host_records()
        .audit()
        .iter()
        .filter(|fact| {
            fact.kind == "refuse"
                && fact.decision == "refused_resolve"
                && fact.call_id == pending_id
        })
        .count()
}

/// Socket resolve, a sheet key, and a click on the approval button are
/// refused. The pending stays, and the desktop `approve_pending` path still
/// grants.
#[test]
fn socket_and_synthetic_resolve_are_refused() {
    let mut h = HostHarness::new();
    let assistant = h.add_assistant_pane();
    h.run_frames(2);
    let workspace = h.workspace_root();
    let args = r#"{"game_id":"game-1","move":"e2e4","expected_revision":0,"operation_id":"op-socket-refuse"}"#;
    let mon = monitor();
    let pending_id = match mon.admit(AdmitRequest {
        call_id: "call-socket-refuse",
        tool: "chess.play",
        input_json: args,
        principal: &crate::broker::principal::Principal::agent("agent:chess").expect("named agent"),
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root: &workspace,
        context_id: 1,
        package_id: "chess",
        instance_id: 1,
        target_type: TargetType::PluginConnector,
    }) {
        Admission::Required { pending_request_id } => pending_request_id,
        Admission::Proceed { .. } => panic!("expected a pending ask, grant matched"),
        Admission::Denied { code } => panic!("expected a pending ask, denied {code}"),
    };

    let resolve_path = crate::testing::reply::expect("resolve");
    h.inject_ipc(HostRequest::ResolvePermissionRequest {
        pending_request_id: pending_id.clone(),
        choice: "always".to_string(),
        response_file: resolve_path.clone(),
    });
    pump_until(&mut h, |_| crate::testing::reply::answered(&resolve_path));
    let resolve_body = crate::testing::reply::read_to_string(&resolve_path).unwrap();
    assert!(resolve_body.contains("permission_denied"), "{resolve_body}");
    assert!(
        mon.host_records().pending_id(&pending_id).is_some(),
        "resolve leaves the pending"
    );

    let key_path = crate::testing::reply::expect("key");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id: assistant,
        key: "enter".to_string(),
        response_file: Some(key_path.clone()),
    });
    pump_until(&mut h, |_| crate::testing::reply::answered(&key_path));
    let key_body = crate::testing::reply::read_to_string(&key_path).unwrap();
    assert!(key_body.contains("permission_denied"), "{key_body}");

    let (win, tile) = h
        .app
        .find_pane_in_any_window(assistant)
        .expect("assistant tile");
    let rect = h.app.windows[win]
        .tree
        .tiles
        .rect(tile)
        .expect("assistant rect");
    let abs = rect.min + egui::vec2(12.0, 8.0);
    h.app.approval_buttons.push(crate::app::ApprovalButton {
        label: "Allow once".to_string(),
        bounds: [abs.x - 4.0, abs.y - 4.0, abs.x + 24.0, abs.y + 12.0],
        pending_request_id: pending_id.clone(),
    });
    let click_path = crate::testing::reply::expect("click");
    h.inject_ipc(HostRequest::ClickPane {
        pane_id: assistant,
        x: 12.0,
        y: 8.0,
        button: Some("left".to_string()),
        response_file: Some(click_path.clone()),
    });
    pump_until(&mut h, |_| crate::testing::reply::answered(&click_path));
    let click_body = crate::testing::reply::read_to_string(&click_path).unwrap();
    assert!(click_body.contains("permission_denied"), "{click_body}");

    assert!(
        refuse_rows(&mon, &pending_id) >= 3,
        "one refuse row per attempt, got {}",
        refuse_rows(&mon, &pending_id)
    );
    assert!(
        mon.host_records().pending_id(&pending_id).is_some(),
        "the pending stays"
    );
    assert!(
        mon.approve_pending(&pending_id, ApprovalChoice::Once)
            .is_ok(),
        "the desktop path can still approve"
    );
    log::info!("permission_gate: socket and synthetic resolve refused");
}

#[test]
fn agents_chess_approval_scene() {
    let scene =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/scenes/agents-chess-approval.toml");
    let out = std::env::temp_dir().join(format!("plexi-chess-approval-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&out);
    let report = crate::scenes::run_scene(&scene, &out, false);
    assert!(
        report.passed,
        "agents-chess-approval scene failed: {}",
        serde_json::to_string_pretty(&report).unwrap_or_default()
    );
    log::info!("permission_gate: chess approval scene passed");
}

#[test]
fn list_plugin_tools_snapshots_live_registry_for_context() {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    let pane = h.launch_bundled_view("chess", &[]);
    let ctx = h.app.windows[h.app.active_window].context_id;
    pump_until(&mut h, |_| {
        crate::plexi_ai::tool_dispatch::pane_has_registered_tools(pane)
    });

    let query = |h: &mut HostHarness,
                 plugin_id: Option<&str>,
                 context_id: Option<u64>|
     -> serde_json::Value {
        let reply = crate::testing::reply::expect("app-tools");
        let req = HostRequest::ListPluginTools {
            plugin_id: plugin_id.map(str::to_string),
            context_id,
            response_file: reply.clone(),
        };
        let line = serde_json::to_string(&req).unwrap();
        let mut ack = Vec::new();
        // An outside process: this test process, walked to the root.
        crate::app::handle_socket_line_in(
            &crate::config::config_dir(),
            &line,
            &h.ipc_tx,
            Some(&crate::broker::caller::PeerWitness::capture(std::process::id())),
            &mut ack,
        );
        pump_until(h, |_| {
            crate::testing::reply::answered(&reply)
        });
        serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap()
    };

    let all = query(&mut h, None, None);
    assert_eq!(all["ok"], true, "{all}");
    assert_eq!(all["context_id"], ctx, "{all}");
    let tools = all["tools"].as_array().expect("tools array");
    let play = tools
        .iter()
        .find(|t| t["name"] == "chess.play")
        .expect("chess.play in live tool registry snapshot");
    assert_eq!(play["provider_name"], "chess.play");
    assert_eq!(play["plugin_id"], "chess");
    assert_eq!(play["pane_id"], pane);
    assert_eq!(play["context_id"], ctx);
    assert!(!play["description"].as_str().unwrap_or("").is_empty());
    assert_eq!(play["input_schema"]["type"], "object");
    assert_eq!(play["output_schema"]["type"], "object");

    let filtered_empty = query(&mut h, Some("nonexistent-app"), None);
    assert_eq!(filtered_empty["ok"], true);
    assert_eq!(filtered_empty["tools"].as_array().unwrap().len(), 0);

    let unknown_ctx = query(&mut h, None, Some(999_999));
    assert_eq!(unknown_ctx["ok"], false);
    assert!(unknown_ctx["error"]
        .as_str()
        .unwrap_or("")
        .contains("context 999999 not found"));
}

#[test]
fn pane_close_retires_standing_grants_and_rejects_late_answers() {
    use crate::broker::gate::{Admission, AdmitRequest, ApprovalChoice, PermissionMonitor};
    use crate::broker::principal::Principal;
    use crate::broker::{ActorScope, TargetType};

    let mut h = HostHarness::new();
    let id = h.add_focused_terminal();
    let principal = Principal::Pane(h.app.pane_principal(id).unwrap());
    let profile = crate::config::config_dir();
    let monitor = PermissionMonitor::for_profile(&profile).unwrap();
    let workspace = h.workspace_root();
    let admit = |tool: &str| {
        monitor.admit(AdmitRequest {
            call_id: tool,
            tool,
            input_json: "{}",
            principal: &principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: &workspace,
            context_id: 1,
            package_id: "",
            instance_id: id,
            target_type: TargetType::HostTool,
        })
    };
    let Admission::Required { pending_request_id } = admit("test.standing") else {
        panic!("expected an approval");
    };
    monitor
        .approve_pending(&pending_request_id, ApprovalChoice::Session)
        .unwrap();
    assert!(matches!(admit("test.standing"), Admission::Proceed { .. }));
    let Admission::Required {
        pending_request_id: late,
    } = admit("test.late")
    else {
        panic!("expected a second approval");
    };

    h.app.close_pane_by_id(id);
    assert!(monitor.records_for(&principal).entries().is_empty());
    assert!(monitor
        .approve_pending(&late, ApprovalChoice::Session)
        .is_err());
    assert!(matches!(admit("test.standing"), Admission::Denied { .. }));
}

#[test]
fn create_agent_approve_mints_pane_scoped_grant_and_retry_succeeds() {
    use crate::broker::gate::{
        NeedsYouDetails, NeedsYouFile, NeedsYouKind, ResolveSurface, RunOutcome,
    };

    let _mesh = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let other_pane = h.add_focused_terminal();
    let workspace = h.workspace_root();
    let profile_dir = crate::config::config_dir();

    let call_create_agent =
        |h: &mut HostHarness, agent_name: &str, caller_pane: u64| -> serde_json::Value {
            let reply = crate::testing::reply::expect("create-agent");
            let req = HostRequest::AgentsApi {
                op: "create_agent".to_string(),
                payload: serde_json::json!({
                    "workspace": h.workspace_root(),
                    "name": agent_name,
                    "grants": ["agents.ping=allow"],
                }),
                response_file: reply.clone(),
            };
            let line = serde_json::to_string(&req).unwrap();
            let mut ack = Vec::new();
            let peer = [h.shell_pid(caller_pane)];
            crate::app::handle_socket_line(&line, &h.ipc_tx, Some(&peer), &mut ack);
            pump_until(h, |_| {
                crate::testing::reply::answered(&reply)
            });
            serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap()
        };

    // 1. From an ungranted pane, `create_agent` with `agents.ping=allow` is denied
    //    and files exactly one `permission_request` needs-you item.
    let first = call_create_agent(&mut h, "worker", pane);
    assert_eq!(first["ok"], false, "{first}");
    assert_eq!(first["error_code"], "permission_denied", "{first}");
    let needs_you_id = first["needs_you_id"]
        .as_str()
        .expect("refusal must return needs_you_id")
        .to_string();

    let mon = monitor();
    let open_before = mon.host_records().questions(true);
    assert_eq!(open_before.len(), 1, "{open_before:?}");
    assert_eq!(open_before[0].id, needs_you_id);
    assert_eq!(open_before[0].kind, NeedsYouKind::PermissionRequest);

    // 2. Approve the permission request from the desktop surface.
    let receipt = mon
        .resolve_needs_you_from(&needs_you_id, true, ResolveSurface::Desktop)
        .expect("desktop approve must succeed");
    assert_eq!(receipt.run_outcome, RunOutcome::Unblocked);

    let principal = crate::broker::principal::Principal::Pane(h.app.pane_principal(pane).unwrap());
    assert!(mon.records_for(&principal).entries().iter().any(|row| row.tool == "agents.ping"));

    // Audit `grant` fact (and `needs_you` fact) carries a non-empty `grant_id`.
    let audit_rows = mon.host_records().audit();
    let grant_fact = audit_rows
        .iter()
        .find(|row| row.kind == "grant" && row.resource_id == "agents.ping")
        .expect("expected grant audit fact for agents.ping");
    assert!(
        !grant_fact.grant_id.is_empty(),
        "audit grant fact must carry non-empty grant_id: {grant_fact:?}"
    );
    let ny_fact = audit_rows
        .iter()
        .find(|row| row.kind == "needs_you" && row.operation_id == needs_you_id)
        .expect("expected needs_you audit fact");
    assert_eq!(ny_fact.grant_id, grant_fact.grant_id);

    // 3. Retry the same `create_agent` from the same pane -> `ok: true`, no second needs-you filed.
    let needs_you_total_before_retry = mon.host_records().questions(false).len();
    let retry = call_create_agent(&mut h, "worker", pane);
    assert_eq!(
        retry["ok"], true,
        "retry after approve must succeed: {retry}"
    );
    assert!(
        mon.host_records().questions(true).is_empty(),
        "no open needs-you after successful retry: {:?}",
        mon.host_records().questions(true)
    );
    assert_eq!(
        mon.host_records().questions(false).len(),
        needs_you_total_before_retry,
        "retry must not file a second needs-you item"
    );

    // 4. The minted grant does not leak to a different pane.
    let other_pane_try = call_create_agent(&mut h, "worker-other-pane", other_pane);
    assert_eq!(
        other_pane_try["error_code"], "permission_denied",
        "different pane must not inherit pane-scoped grant: {other_pane_try}"
    );

    // 5. The minted grant does not leak across a new host session.
    let reloaded = PermissionMonitor::reload_for_test(&profile_dir);
    assert_ne!(reloaded.session_id(), mon.session_id());
    let next_session_try = call_create_agent(&mut h, "worker-next-session", pane);
    assert_eq!(
        next_session_try["error_code"], "permission_denied",
        "new host session must not inherit session-scoped pane grant: {next_session_try}"
    );

    // 6. Approving a PermissionRequest with neither run nor pane does not claim `unblocked`.
    let orphan_id = reloaded
        .file_needs_you_with_details(
            NeedsYouFile {
                kind: NeedsYouKind::PermissionRequest,
                actor: crate::broker::principal::RecordOwner::Host("pane".to_string()),
                resource: "agents.ping".to_string(),
                summary: "orphan request without run or pane".to_string(),
                expires_at: None,
                run_tag: None,
            },
            Some(NeedsYouDetails {
                workspace: Some(workspace.display().to_string()),
                tool: Some("agents.ping".to_string()),
                ..Default::default()
            }),
        )
        .unwrap();
    let orphan_receipt = reloaded
        .resolve_needs_you_from(&orphan_id, true, ResolveSurface::Desktop)
        .expect("resolve orphan permission_request");
    assert_eq!(
        orphan_receipt.run_outcome,
        RunOutcome::OutcomeUnknown,
        "approve with neither run nor pane must not claim unblocked: {orphan_receipt:?}"
    );
}

#[test]
fn human_pane_creates_agent_in_own_context_and_spawned_agent_is_narrowed_by_grants() {
    let _mesh = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let human_pane = h.add_focused_terminal();
    let human_pid = h.terminal_backend(human_pane).child_pid();
    assert!(
        h.app.terminal_incarnation(human_pane).is_some_and(|t| t.is_desktop_granted()),
        "host-spawned user terminal must be human-owned"
    );
    let workspace = h.workspace_root();

    let call_agents_api = |h: &mut HostHarness,
                           op: &str,
                           payload: serde_json::Value,
                           ancestry: Option<&[u32]>|
     -> serde_json::Value {
        let reply = crate::testing::reply::expect("agents-api");
        let req = HostRequest::AgentsApi {
            op: op.to_string(),
            payload,
            response_file: reply.clone(),
        };
        let line = serde_json::to_string(&req).unwrap();
        let mut ack = Vec::new();
        crate::app::handle_socket_line(&line, &h.ipc_tx, ancestry, &mut ack);
        pump_until(h, |_| {
            crate::testing::reply::answered(&reply)
        });
        serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap()
    };

    // 1. Human pane in context A creates agent `worker` with `agents.ping=allow`
    //    -> `ok: true`, no needs-you filed.
    let created = call_agents_api(
        &mut h,
        "create_agent",
        serde_json::json!({
            "workspace": workspace,
            "name": "worker",
            "grants": ["agents.ping=allow"],
        }),
        Some(&[human_pid]),
    );
    // No pane is the person (stint 1285): widening files a request, a
    // desktop click grants the pane exactly that, and the retry succeeds.
    assert_eq!(created["ok"], false, "{created}");
    let filed = created["needs_you_id"].as_str().expect("a filed request");
    monitor()
        .resolve_needs_you_from(filed, true, crate::broker::gate::ResolveSurface::Desktop)
        .expect("desktop approve");
    let created = call_agents_api(
        &mut h,
        "create_agent",
        serde_json::json!({
            "workspace": workspace,
            "name": "worker",
            "grants": ["agents.ping=allow"],
        }),
        Some(&[human_pid]),
    );
    assert_eq!(
        created["ok"], true,
        "create_agent after the desktop approval: {created}"
    );

    // 2. Spawn a run on `worker` and verify it only has `agents.ping` (narrowed by grants).
    let run_reply = call_agents_api(
        &mut h,
        "spawn_run",
        serde_json::json!({
            "workspace": workspace,
            "agent": "worker",
            "admission": "adm-0888-worker",
            "journal_only": true,
        }),
        Some(&[human_pid]),
    );
    assert_eq!(run_reply["ok"], true, "{run_reply}");
    let run_id = run_reply["run"]["id"].as_str().unwrap().to_string();

    let ping_call = call_agents_api(
        &mut h,
        "call",
        serde_json::json!({
            "workspace": workspace,
            "run_id": run_id,
            "tool": "agents.ping",
            "input_json": "{}",
        }),
        Some(&[human_pid]),
    );
    assert_eq!(
        ping_call["ok"], true,
        "granted tool must succeed: {ping_call}"
    );

    let admin_call = call_agents_api(
        &mut h,
        "call",
        serde_json::json!({
            "workspace": workspace,
            "run_id": run_id,
            "tool": "agents.admin",
            "input_json": "{}",
        }),
        Some(&[human_pid]),
    );
    assert_eq!(
        admin_call["ok"], false,
        "ungranted tool must be refused: {admin_call}"
    );
    assert_eq!(
        admin_call["error_code"], "permission_denied",
        "{admin_call}"
    );

    // 3. Delegating a child with a wider grant (`agents.admin=allow`) is refused by subset check.
    let wider_delegate = call_agents_api(
        &mut h,
        "delegate",
        serde_json::json!({
            "workspace": workspace,
            "parent_run": run_id,
            "name": "sub-wider",
            "grants": ["agents.admin=allow"],
        }),
        Some(&[human_pid]),
    );
    assert_eq!(wider_delegate["ok"], false, "{wider_delegate}");
    assert_eq!(
        wider_delegate["error_code"], "permission_denied",
        "{wider_delegate}"
    );
}

#[test]
fn human_pane_has_no_authority_over_other_or_nested_context_secrets_and_grants() {
    use crate::workspace::secrets::{self, manager::SecretInventory};

    let _mesh = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let human_pane = h.add_focused_terminal();
    let human_pid = h.terminal_backend(human_pane).child_pid();
    let root_a = crate::platform::path::canonical_or_self(&h.workspace_root());
    let dir_b = tempfile::tempdir().unwrap();
    let root_b = crate::platform::path::canonical_or_self(dir_b.path());
    let nested_b = root_a.join("nested-b");
    std::fs::create_dir_all(&nested_b).unwrap();

    let channel_dir = crate::config::workspace_channel_dir();
    let cfg_a = secrets::init_workspace(&root_a, &channel_dir).unwrap();
    let cfg_b = secrets::init_workspace(&root_b, &channel_dir).unwrap();
    let cfg_nested = secrets::init_workspace(&nested_b, &channel_dir).unwrap();
    for root in [&root_a, &root_b, &nested_b] {
        secrets::approve_workspace_for_test(root);
    }

    let mon = monitor();
    let sys_store = secrets::system_store(crate::broker::custody::TEST_HOST);

    sys_store
        .set(
            &secrets::workspace_account_for_test(&cfg_a.id, "SECRET_A"),
            "canary-a-0888",
        )
        .unwrap();
    sys_store
        .set(
            &secrets::workspace_account_for_test(&cfg_b.id, "SECRET_B"),
            "canary-b-0888",
        )
        .unwrap();
    sys_store
        .set(
            &secrets::workspace_account_for_test(&cfg_nested.id, "SECRET_NESTED"),
            "canary-nested-0888",
        )
        .unwrap();

    let call_agents_api = |h: &mut HostHarness, op: &str, payload: serde_json::Value| {
        let reply = crate::testing::reply::expect("ctx-scope");
        let req = HostRequest::AgentsApi {
            op: op.to_string(),
            payload,
            response_file: reply.clone(),
        };
        let line = serde_json::to_string(&req).unwrap();
        let mut ack = Vec::new();
        crate::app::handle_socket_line(&line, &h.ipc_tx, Some(&[human_pid]), &mut ack);
        pump_until(h, |_| {
            crate::testing::reply::answered(&reply)
        });
        serde_json::from_str::<serde_json::Value>(&crate::testing::reply::read_to_string(&reply).unwrap())
            .unwrap()
    };

    // 1. Human pane in context A cannot create agents or list agents/grants in sibling context B
    //    or nested context `nested_b` inside A's directory.
    for target_ws in [&root_b, &nested_b] {
        let create_resp = call_agents_api(
            &mut h,
            "create_agent",
            serde_json::json!({
                "workspace": target_ws,
                "name": "intruder",
                "grants": ["agents.ping=allow"],
            }),
        );
        assert_eq!(
            create_resp["ok"],
            false,
            "must refuse target {}: {create_resp}",
            target_ws.display()
        );
        assert_eq!(
            create_resp["error_code"], "permission_denied",
            "{create_resp}"
        );

        let list_agents_resp = call_agents_api(
            &mut h,
            "list_agents",
            serde_json::json!({
                "workspace": target_ws,
            }),
        );
        assert_eq!(list_agents_resp["ok"], false, "{list_agents_resp}");
        assert_eq!(
            list_agents_resp["error_code"], "permission_denied",
            "{list_agents_resp}"
        );

        let list_grants_resp = call_agents_api(
            &mut h,
            "list_grants",
            serde_json::json!({
                "workspace": target_ws,
            }),
        );
        assert_eq!(list_grants_resp["ok"], false, "{list_grants_resp}");
        assert_eq!(
            list_grants_resp["error_code"], "permission_denied",
            "{list_grants_resp}"
        );
    }
    assert!(
        mon.host_records().questions(true).is_empty(),
        "cross-context refusal must not file needs-you: {:?}",
        mon.host_records().questions(true)
    );

    // 2. Human pane in context A cannot read context B's or nested context B's secrets via SecretGet.
    for (target_ws, secret_name, canary) in [
        (&root_b, "SECRET_B", "canary-b-0888"),
        (&nested_b, "SECRET_NESTED", "canary-nested-0888"),
    ] {
        let body = super::socket_policy_tests::send(
            &mut h,
            serde_json::json!({"type":"secret_get","name":secret_name,"workspace_root":target_ws}),
            Some(crate::broker::caller::PeerWitness::for_live_pids(&[
                human_pid,
            ])),
        );
        assert_eq!(
            body["status"], "denied",
            "must deny cross-context secret_get: {body}"
        );
        assert_eq!(body["error_code"], "permission_denied", "{body}");
        assert!(!body.to_string().contains(canary));
    }

    // 3. Default inventory trusts the pane's live scope on the host.
    let monitor = crate::broker::gate::PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let peer = crate::broker::caller::PeerWitness::for_live_pids(&[human_pid]);
    let mut list = |cwd: &std::path::Path| {
        let request = serde_json::json!({"type":"secret_list","cwd":cwd});
        let reply = crate::testing::socket_policy_tests::send(
            &mut h, request.clone(), Some(peer.clone()),
        );
        assert_eq!(reply["error_code"], "permission_denied", "{reply}");
        let error = reply["error"].as_str().unwrap();
        let pending = monitor.host_records().pending().into_iter()
            .find(|row| row.tool == "secret.list" && error.contains(&row.pending_request_id))
            .unwrap();
        monitor.approve_pending(&pending.pending_request_id, crate::broker::gate::ApprovalChoice::Once)
            .unwrap();
        let reply = crate::testing::socket_policy_tests::send(&mut h, request, Some(peer.clone()));
        serde_json::from_value::<SecretInventory>(reply.clone()).unwrap_or_else(|error| {
            panic!("missing inventory: {error}: {reply}")
        })
    };
    let inv_a = list(&root_a).entries;
    assert!(inv_a.iter().any(|e| e.name == "SECRET_A"));
    assert!(
        !inv_a
            .iter()
            .any(|e| e.name == "SECRET_B" || e.name == "SECRET_NESTED"),
        "context A inventory must not include sibling or nested context secrets"
    );
    for target in [&root_b, &nested_b] {
        let inventory = list(target);
        assert!(inventory.entries.iter().all(|entry| entry.scope == "global"));
        assert!(matches!(
            inventory.skipped.as_slice(),
            [crate::workspace::secrets::manager::SkippedSecrets::OutsidePaneContext { path, .. }]
                if path == target
        ));
    }
}

#[test]
fn agent_spawned_pane_does_not_get_human_authority() {
    use crate::broker::gate::{NeedsYouKind, ResolveSurface};

    let _mesh = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let human_pane = h.add_focused_terminal();
    assert!(h.app.terminal_incarnation(human_pane).is_some_and(|t| t.is_desktop_granted()));

    // 1. Spawn an agent pane (`agent_pane: true`).
    let (_, human_tile) = h.app.find_pane_in_any_window(human_pane).unwrap();
    let context = h.app.pane_context_env_for_window(0);
    let launch = h.app.terminal_launch(
        crate::broker::pane_authority::GrantSource::OutsideProcess,
        context,
        None,
        None,
    );
    let agent_pane = h
        .app
        .spawn_terminal_pane_at(
            crate::pane_ops::create::SplitPlacement {
                win_idx: 0,
                target_tile: human_tile,
                vertical: true,
                new_pane_first: false,
                keep_focus: true,
            },
            launch,
        )
        .expect("agent pane");
    assert!(
        !h.app.terminal_incarnation(agent_pane).is_some_and(|t| t.is_desktop_granted()),
        "agent pane must not be human-owned"
    );

    // 2. Agent pane spawns a plain terminal pane via `pane new` (no `agent`,
    //    only `from_pane_id: Some(agent_pane)` / peer ancestry). It must ALSO not be human-owned.
    let agent_pid = h.terminal_backend(agent_pane).child_pid();
    let spawn_child_reply = crate::testing::reply::expect("spawn-child");
    let child_line = serde_json::json!({
        "type": "spawn_pane",
        "type_id": "terminal",
        "from_pane_id": agent_pane,
        "response_file": spawn_child_reply.clone(),
    })
    .to_string();
    let mut ack = Vec::new();
    crate::app::handle_socket_line(&child_line, &h.ipc_tx, Some(&[agent_pid]), &mut ack);
    pump_until(&mut h, |_| crate::testing::reply::answered(&spawn_child_reply));
    let child_spawn_json: serde_json::Value =
        serde_json::from_str(&crate::testing::reply::read_to_string(&spawn_child_reply).unwrap()).unwrap();
    let child_shell_pane = child_spawn_json["pane_id"]
        .as_u64()
        .expect("child shell pane_id");
    assert!(
        !h.app.terminal_incarnation(child_shell_pane).is_some_and(|t| t.is_desktop_granted()),
        "plain shell spawned by an agent pane via `pane new` must never qualify as human-owned"
    );

    // 3. `create_agent` from `child_shell_pane` is denied and files a `permission_request` needs-you item.
    let child_pid = h.terminal_backend(child_shell_pane).child_pid();
    let call_create_agent = |h: &mut HostHarness, name: &str, grant: &str| -> serde_json::Value {
        let reply = crate::testing::reply::expect("agent-child-agent");
        let req = HostRequest::AgentsApi {
            op: "create_agent".to_string(),
            payload: serde_json::json!({
                "workspace": h.workspace_root(),
                "name": name,
                "grants": [grant],
            }),
            response_file: reply.clone(),
        };
        let line = serde_json::to_string(&req).unwrap();
        let mut ack = Vec::new();
        crate::app::handle_socket_line(&line, &h.ipc_tx, Some(&[child_pid]), &mut ack);
        pump_until(h, |_| {
            crate::testing::reply::answered(&reply)
        });
        serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap()
    };

    let denied = call_create_agent(&mut h, "worker-child", "agents.ping=allow");
    assert_eq!(denied["ok"], false, "{denied}");
    assert_eq!(denied["error_code"], "permission_denied", "{denied}");
    let needs_you_id = denied["needs_you_id"]
        .as_str()
        .expect("agent-spawned pane must file needs-you")
        .to_string();

    let mon = monitor();
    let open = mon.host_records().questions(true);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, needs_you_id);
    assert_eq!(open[0].kind, NeedsYouKind::PermissionRequest);

    // 4. Desktop approval mints a pane-session grant for `agents.ping` on `child_shell_pane`,
    //    allowing retry of `agents.ping=allow` while still refusing `agents.admin=allow`.
    mon.resolve_needs_you_from(&needs_you_id, true, ResolveSurface::Desktop)
        .unwrap();
    let retry = call_create_agent(&mut h, "worker-child", "agents.ping=allow");
    assert_eq!(
        retry["ok"], true,
        "retry after pane-session grant must succeed: {retry}"
    );

    let ungranted = call_create_agent(&mut h, "worker-admin", "agents.admin=allow");
    assert_eq!(ungranted["ok"], false, "{ungranted}");
    assert_eq!(ungranted["error_code"], "permission_denied", "{ungranted}");
}

// ── Stint 1264: synthetic clicks on the bundled Permissions view ────────────

fn permissions_button(h: &HostHarness, pane_id: u64, label: &str) -> Option<String> {
    h.app.windows[h.app.active_window]
        .panes
        .get(&pane_id)
        .and_then(crate::host::pane::Pane::as_view)
        .map(|pane| pane.semantic_state())?
        .nodes
        .into_iter()
        .find(|node| node.role == "button" && node.label.as_deref() == Some(label))
        .and_then(|node| node.r#ref)
}

/// `plexi pane click <pane> --node <ref>`: the route that skips
/// `refuse_synthetic_approval` and reaches the plugin's own button handler.
#[track_caller]
fn node_click_permissions_button(h: &mut HostHarness, pane_id: u64, label: &str) {
    pump_until(h, |h| permissions_button(h, pane_id, label).is_some());
    let node = permissions_button(h, pane_id, label).expect("button node");
    click_permissions_node(h, pane_id, label, &node);
}

#[track_caller]
fn click_permissions_node(h: &mut HostHarness, pane_id: u64, label: &str, node: &str) {
    let response = crate::testing::reply::expect(&format!("node-{label}"));
    h.inject_node_click(pane_id, node, Some(response.clone()));
    pump_until(h, |_| crate::testing::reply::answered(&response));
    let body = crate::testing::reply::read_to_string(&response).unwrap();
    assert!(body.contains("\"ok\":true"), "{label} node click: {body}");
}

fn permission_changes(mon: &PermissionMonitor) -> Vec<String> {
    mon.host_records()
        .questions(true)
        .into_iter()
        .filter(|row| row.kind == crate::broker::gate::NeedsYouKind::PermissionChange)
        .map(|row| row.id)
        .collect()
}

/// Every permission row except plugin-folder trust, which these tests set up
/// to launch fixtures (stint 1398) and never act on.
fn entry_kinds(mon: &PermissionMonitor) -> Vec<(String, String)> {
    mon.host_records()
        .entries()
        .into_iter()
        .filter(|entry| entry.tool != crate::host::plugin_admission::TRUST_FOLDER_TOOL)
        .map(|entry| (entry.id, entry.kind))
        .collect()
}

fn admit_probe(mon: &PermissionMonitor, workspace: &Path, call: &str, tool: &str) -> String {
    match mon.admit(AdmitRequest {
        call_id: call,
        tool,
        input_json: "{}",
        principal: &crate::broker::principal::Principal::agent("agent:synthetic-probe")
            .expect("named agent"),
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root: workspace,
        context_id: 1,
        package_id: "synthetic-probe",
        instance_id: 1,
        target_type: TargetType::HostTool,
    }) {
        Admission::Required { pending_request_id } => pending_request_id,
        _ => panic!("{tool} must ask"),
    }
}

fn seed_keyed_permission_grants(mon: &PermissionMonitor, workspace: &Path, second: Decision) {
    let now = mon.now_secs();
    for (offset, (id, decision)) in [("grant-a", Decision::Allow), ("grant-b", second)]
        .into_iter()
        .enumerate()
    {
        let binding = ExactBinding {
            agent_run: None,
            actor: crate::broker::principal::Principal::agent(&format!("agent:{id}"))
                .unwrap()
                .into(),
            actor_scope: ActorScope::User,
            trust_origin: "host".into(),
            workspace_root: workspace.into(),
            target_type: TargetType::HostTool,
            target_id: "probe.same-tool".into(),
            resource_scope: ResourceScope::Workspace,
            resource_id: None,
            args_fingerprint: fingerprint_args("{}").unwrap(),
            session_id: None,
            package_id: "synthetic-probe".into(),
            instance_id: None,
            context_id: None,
            call_id: String::new(),
            operation_id: String::new(),
        };
        let mut grant = GrantRecord::from_binding(
            &binding,
            decision,
            GrantDuration::Always,
            GrantSource::User,
            id,
        );
        grant.created_at = now - 2 + offset as i64;
        mon.seed_grants_for_test([grant], TestGrantSeed::Live);
    }
}

#[test]
fn keyed_list_fix_round_permission_revoke_follows_physical_input_order() {
    use egui::Key::{ArrowDown, X};

    for (keys, revoked, survivor) in [
        ([ArrowDown, X], "grant-b", "grant-a"),
        ([X, ArrowDown], "grant-a", "grant-b"),
    ] {
        let mut h = HostHarness::new();
        let mon = monitor();
        let workspace = h.workspace_root();
        seed_keyed_permission_grants(&mon, &workspace, Decision::Allow);
        let pane = super::open_bundled_view(&mut h.app, "permissions", &[], workspace)
            .expect("launch bundled Permissions");
        h.wait_for_first_render(pane);
        h.focus_pane(pane).run_frames(3);
        h.frame(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: super::physical_key_taps(&keys).collect(),
            ..Default::default()
        });
        let revocations = || {
            mon.host_records()
                .audit()
                .into_iter()
                .filter(|fact| fact.kind == "revoke")
                .map(|fact| fact.grant_id)
                .collect::<Vec<_>>()
        };
        pump_until(&mut h, |_| !revocations().is_empty());
        assert_eq!(revocations(), [revoked], "broker effects for {keys:?}");
        let outcome = format!("revoke applied for {revoked}");
        pump_until(&mut h, |h| {
            h.app.windows[h.app.active_window].panes[&pane].as_view().unwrap()
                .semantic_state().nodes.iter().any(|node| node.label.as_deref() == Some(&outcome))
        });
        assert_eq!(revocations(), [revoked], "broker effects for {keys:?}");
        let remaining = entry_kinds(&mon);
        assert!(remaining.iter().any(|(id, _)| id == survivor));
        assert!(!remaining.iter().any(|(id, _)| id == revoked));
    }
}

/// Stint 1279 A3b: synthetic input is withheld from the Permissions view by
/// the running guest's verified role, not by its declared id, and the role is
/// the live generation's: a reload onto a copy that is not the bundled start
/// loses it, a reload back onto the bundled start regains it.
#[test]
fn synthetic_input_guard_follows_the_live_verified_permissions_role() {
    use crate::host::plugin_admission::Basis;
    let mut h = HostHarness::new();
    let workspace = h.workspace_root();
    let pane = super::open_bundled_view(&mut h.app, "permissions", &[], workspace)
        .expect("launch bundled Permissions");
    h.wait_for_first_render(pane);
    let target = |h: &HostHarness| h.app.synthetic_approval_target(pane, Some("x"), None);
    assert!(target(&h).is_some(), "the bundled Permissions view refuses synthetic input");

    let relaunch = |h: &mut HostHarness, basis| {
        let view = h.app.windows[h.app.active_window]
            .panes
            .get_mut(&pane)
            .and_then(crate::host::pane::Pane::as_view_mut)
            .expect("Permissions view");
        assert_eq!(view.manifest_id, "permissions", "the id is unchanged by reload");
        let crate::host::pane::ViewRuntime::Python(runtime) = &mut view.runtime else {
            panic!("Permissions is a Python guest");
        };
        runtime.relaunch_with_basis_for_test(basis).expect("relaunch");
    };
    relaunch(&mut h, Basis::TrustedFolder);
    assert_eq!(
        target(&h),
        None,
        "a guest declaring the id without the bundled start is not the approval surface"
    );
    relaunch(&mut h, Basis::Bundled);
    assert!(target(&h).is_some(), "the bundled generation regains the role");
}

fn keyed_permissions_ui(second: Decision) -> (crate::ui_tests::PlexiUiHarness, u64) {
    use egui_kittest::kittest::Queryable;

    let mut h = crate::ui_tests::PlexiUiHarness::new_sized(800.0, 600.0);
    let workspace = h.workspace_root().to_path_buf();
    let pane = h.with_app_mut(|app| {
        seed_keyed_permission_grants(&monitor(), &workspace, second);
        super::open_bundled_view(app, "permissions", &[], workspace)
            .expect("launch bundled Permissions")
    });
    h.wait_for_view_frame(pane, std::time::Duration::from_secs(15))
        .expect("first Permissions frame");
    h.focus_pane(pane).expect("Permissions owns input");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while h.harness().query_all_by_label("Open").count() == 0 {
        assert!(std::time::Instant::now() < deadline, "permission inventory did not arrive");
        h.step();
    }
    h.run_steps(3);
    (h, pane)
}

#[test]
fn keyed_list_permissions_tab_walks_open_and_reload() {
    use egui_kittest::kittest::{NodeT, Queryable};

    let (mut h, _) = keyed_permissions_ui(Decision::Allow);
    let row = "probe.same-tool  allow  agent:grant-a  grant-a";
    h.harness().get_by_label(row).click_accesskit();
    h.step();
    let focused = |h: &crate::ui_tests::PlexiUiHarness| {
        h.with_app(|app| {
            app.ctx
                .memory(|memory| memory.focused())
                .map(|id| id.accesskit_id())
        })
    };
    let node_id = |h: &mut crate::ui_tests::PlexiUiHarness, label: &str| {
        h.harness()
            .get_all_by_label(label)
            .find(|node| !node.accesskit_node().is_disabled())
            .unwrap_or_else(|| panic!("missing enabled control {label}"))
            .accesskit_node()
            .locate()
            .0
    };
    let row_id = node_id(&mut h, row);
    assert_eq!(focused(&h), Some(row_id));
    for (modifiers, label) in [
        (egui::Modifiers::NONE, "Open"),
        (egui::Modifiers::NONE, "Reload"),
        (egui::Modifiers::SHIFT, "Open"),
        (egui::Modifiers::SHIFT, row),
    ] {
        h.harness().key_press_modifiers(modifiers, egui::Key::Tab);
        h.run_steps(2);
        assert_eq!(
            focused(&h),
            Some(node_id(&mut h, label)),
            "Tab must reach {label}"
        );
    }
    h.harness()
        .key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Tab);
    h.run_steps(2);
    assert_ne!(focused(&h), Some(row_id), "Shift+Tab must leave the list");
}

#[test]
fn keyed_list_permissions_mixed_selection_pointer_refuses_revoke() {
    check_permissions_mixed_selection(false);
}

#[test]
fn keyed_list_permissions_mixed_selection_accesskit_refuses_open() {
    check_permissions_mixed_selection(true);
}

fn check_permissions_mixed_selection(by_accesskit: bool) {
    use egui::accesskit;
    use egui_kittest::kittest::{NodeT, Queryable};

    let (mut h, pane) = keyed_permissions_ui(Decision::Allow);
    let mon = monitor();
    let original = entry_kinds(&mon);
    let a = "probe.same-tool  allow  agent:grant-a  grant-a";
    let b = "probe.same-tool  allow  agent:grant-b  grant-b";
    h.harness().get_by_label(a).click_accesskit();
    h.step();
    assert_eq!(
        h.harness().get_by_label(a).accesskit_node().is_selected(),
        Some(true)
    );

    let selection_event = if by_accesskit {
        let (target_node, target_tree) = h.harness().get_by_label(b).accesskit_node().locate();
        egui::Event::AccessKitActionRequest(accesskit::ActionRequest {
            action: accesskit::Action::Click,
            target_node,
            target_tree,
            data: None,
        })
    } else {
        let center = h.harness().get_by_label(b).rect().center();
        let pos = center / h.with_app(|app| app.ctx.pixels_per_point());
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        h.harness()
            .input_mut()
            .events
            .extend([egui::Event::PointerMoved(pos), button(true)]);
        h.step();
        button(false)
    };
    let key = if by_accesskit {
        egui::Key::Enter
    } else {
        egui::Key::X
    };
    let capture = crate::testing::test_log::capture();
    let events = &mut h.harness().input_mut().events;
    events.push(selection_event);
    events.extend(super::physical_key_taps(&[key, egui::Key::R]));
    h.step();
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    // The guest processes Reload after any action from the mixed frame.
    while !capture
        .lines()
        .iter()
        .any(|line| line.contains("permissions: reload"))
    {
        assert!(
            Instant::now() < deadline,
            "the guest must process the frame's Reload key"
        );
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        entry_kinds(&mon),
        original,
        "the mixed frame must revoke nothing"
    );
    assert!(
        capture
            .lines()
            .iter()
            .all(|line| !line.contains("plugin UI item action accepted")),
        "the mixed frame must reach neither guest action"
    );
    assert!(
        !h.pane_has_label(pane, "Id: grant-a"),
        "the mixed frame must not open A"
    );
    assert!(
        !h.pane_has_label(pane, "Id: grant-b"),
        "the mixed frame must not open B"
    );
    assert_eq!(
        h.harness().get_by_label(b).accesskit_node().is_selected(),
        Some(true)
    );
    assert!(
        capture.records().iter().any(|(level, line)| {
            *level == log::Level::Info && line.contains("plugin UI list key refused")
        }),
        "the refusal must be logged at info"
    );

    h.harness().key_press(egui::Key::X);
    h.step();
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while !h.pane_has_label(pane, "revoke applied for grant-b") {
        assert!(Instant::now() < deadline, "the next X must revoke B");
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    let expected: Vec<_> = original
        .into_iter()
        .filter(|(id, _)| id != "grant-b")
        .collect();
    assert_eq!(entry_kinds(&mon), expected);
}

#[test]
fn keyed_list_fix_round_permission_open_is_selected_only() {
    use egui_kittest::kittest::Queryable;

    let (mut h, pane) = keyed_permissions_ui(Decision::Allow);
    assert_eq!(h.harness().query_all_by_label("Open").count(), 1);
    let state = h.with_app(|app| {
        app.windows[app.active_window].panes[&pane].as_view().unwrap().semantic_state()
    });
    let open = state.nodes.iter().filter(|node| node.label.as_deref() == Some("Open"))
        .collect::<Vec<_>>();
    assert_eq!(open.len(), 1);
    assert!(state.nodes.iter().any(|node| node.selected && node.children.contains(&open[0].id)));
    h.harness().input_mut().events.extend(
        super::physical_key_taps(&[egui::Key::ArrowDown, egui::Key::Enter]),
    );
    h.step();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !h.pane_has_label(pane, "Id: grant-b") {
        assert!(std::time::Instant::now() < deadline, "Down then Open must open B");
        h.step();
    }
}

#[test]
fn keyed_list_fix_round_permissions_accesskit_exposes_distinct_grants() {
    use egui::accesskit::Role::{Button, ListBoxOption};
    use egui_kittest::kittest::{NodeT, Queryable};

    let (mut h, pane) = keyed_permissions_ui(Decision::Allow);
    let mon = monitor();
    let grants_before = entry_kinds(&mon);
    let state = h.with_app(|app| {
        app.windows[app.active_window].panes[&pane].as_view().unwrap().semantic_state()
    });
    let grant = |id: &str| state.nodes.iter().find(|node| {
        node.role == "list_item"
            && node.label.as_deref().is_some_and(|label| label.starts_with("probe.same-tool  allow")
                && label.contains(&format!("agent:{id}")) && label.ends_with(id))
    }).expect("pane state names the grant by tool, kind, actor and ID");
    let a = grant("grant-a");
    let b = grant("grant-b");
    assert_ne!(a.value, b.value, "pane state exposes each grant's time");
    assert!(a.selected && !b.selected);
    let a_option = h.harness().get_by_role_and_label(ListBoxOption, a.label.as_deref().unwrap());
    assert_eq!(a_option.accesskit_node().is_selected(), Some(true));
    assert_eq!(a_option.accesskit_node().description().as_deref(), a.value.as_deref());
    let b_label = b.label.as_deref().unwrap();
    let b_option = h.harness().get_by_role_and_label(ListBoxOption, b_label);
    assert_eq!(b_option.accesskit_node().is_selected(), Some(false));
    assert_eq!(b_option.accesskit_node().description().as_deref(), b.value.as_deref());
    b_option.click_accesskit();
    h.step();
    assert_eq!(h.harness().get_by_role_and_label(ListBoxOption, b_label)
        .accesskit_node().is_selected(), Some(true));
    assert!(!h.pane_has_label(pane, "Id: grant-b"));
    assert_eq!(entry_kinds(&mon), grants_before);
    h.harness().get_by_role_and_label(Button, "Open").click_accesskit();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !h.pane_has_label(pane, "Id: grant-b") {
        assert!(Instant::now() < deadline, "separate Open button opens selected grant");
        h.step();
    }
    assert_eq!(entry_kinds(&mon), grants_before);
}

#[test]
fn keyed_list_permission_pointer_requires_select_open_and_decide() {
    use egui::accesskit::Role::Button;
    use egui_kittest::kittest::{NodeT, Queryable};

    for (label, decision) in [
        ("Revoke", Decision::Allow),
        ("Allow", Decision::Deny),
        ("Ask again", Decision::Deny),
    ] {
        let (mut h, pane) = keyed_permissions_ui(decision);
        let mon = monitor();
        let original = entry_kinds(&mon);
        let row_b = h.with_app(|app| {
            app.windows[app.active_window].panes[&pane].as_view().unwrap().semantic_state()
                .nodes.into_iter().find(|node| node.role == "list_item"
                    && node.label.as_deref().is_some_and(|name| name.ends_with("grant-b")))
                .expect("second grant")
        });
        assert!(!row_b.selected && row_b.children.is_empty(), "B starts without an action");

        h.harness().get_by_label(row_b.label.as_deref().unwrap()).click();
        h.step();
        assert!(!h.pane_has_label(pane, "Id: grant-b"), "the first click selects");
        assert_eq!(entry_kinds(&mon), original);
        assert!(permission_changes(&mon).is_empty());

        h.harness().get_by_label("Open").click();
        h.step();
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        while !h.pane_has_label(pane, "Id: grant-b") {
            assert!(Instant::now() < deadline, "the second click opens B");
            h.step();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(entry_kinds(&mon), original);
        assert!(permission_changes(&mon).is_empty());

        {
            let mut buttons = h.harness().get_all_by_role_and_label(Button, label)
                .filter(|node| !node.accesskit_node().is_disabled());
            let button = buttons.next().expect("enabled permission decision");
            assert!(buttons.next().is_none(), "exactly one enabled {label}");
            button.click();
        }
        h.step();
        let revoked = label == "Revoke";
        let accepted = || {
            if revoked {
                entry_kinds(&mon).iter().all(|(id, _)| id != "grant-b")
            } else {
                permission_changes(&mon).len() == 1
            }
        };
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        while !accepted() {
            assert!(Instant::now() < deadline, "the third click submits {label}");
            h.step();
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut expected = original;
        if revoked {
            expected.retain(|(id, _)| id != "grant-b");
        }
        assert_eq!(entry_kinds(&mon), expected);
    }
}

/// Stint 1264 guarantee under synthetic input. A node click on the genuine
/// bundled Permissions view reaches the plugin, and the plugin's message is
/// never a human decision: Allow and Ask again only file a Needs you item and
/// change no grant; Revoke (narrowing) applies. The filed item cannot then be
/// approved by any synthetic route on the decision overlay where it is shown;
/// only a desktop click approves it.
#[test]
fn synthetic_permissions_view_clicks_only_file_needs_you_and_cannot_approve_it() {
    let mut h = HostHarness::new();
    let workspace = h.workspace_root();
    let mon = monitor();
    // Keep probe rows ahead of another plugin's grant without depending on
    // wall-clock seconds or grant-id ordering.
    let now = mon.now_secs();
    mon.set_now_for_test(now - 1);
    let pending = admit_probe(&mon, &workspace, "call-pending", "probe.pending");
    mon.set_now_for_test(now);
    mon.seed_grants_for_test(
        [crate::broker::GrantRecord::plugin_capability(
            "bystander",
            &workspace,
            crate::app::permissions::Capability::FsRead,
            crate::broker::Decision::Allow,
        )],
        TestGrantSeed::Seal,
    );
    // Synthetic clicks must preserve this grant as well as the probe asks.
    let other_grants: Vec<_> = entry_kinds(&mon)
        .into_iter()
        .filter(|(_, kind)| kind != "pending")
        .collect();
    assert_eq!(other_grants.len(), 1, "only the bystander grant");
    assert_eq!(other_grants[0].1, "allow");
    let before_launch = entry_kinds(&mon);

    let pane = super::open_bundled_view(&mut h.app, "permissions", &[], workspace.clone())
        .expect("launch bundled Permissions");
    h.wait_for_first_render(pane);
    assert_eq!(
        entry_kinds(&mon),
        before_launch,
        "launching a plugin that declares a timer grants nothing (stint 1238)"
    );
    let before_allow = entry_kinds(&mon);

    // (a) Allow on a pending ask: a Needs you item, no grant, ask still pending.
    node_click_permissions_button(&mut h, pane, "Open");
    node_click_permissions_button(&mut h, pane, "Allow");
    pump_until(&mut h, |_| permission_changes(&mon).len() == 1);
    assert!(
        mon.host_records().pending_id(&pending).is_some(),
        "the ask is still pending"
    );
    assert_eq!(
        entry_kinds(&mon),
        before_allow,
        "Allow must change no grant"
    );

    // (b) What a synthetic click can still do: narrow. Revoke denies the ask.
    let back_before_revoke = permissions_button(&h, pane, "Back").expect("Back before refresh");
    node_click_permissions_button(&mut h, pane, "Revoke");
    pump_until(&mut h, |_| {
        mon.host_records().pending_id(&pending).is_none()
    });
    // Force the inventory rebuild to land after resolving Back and before its
    // click. The selected pending row disappears and selection clears.
    // Back must retain its identity while no other entry is opened implicitly.
    pump_until(&mut h, |h| {
        h.app.windows[h.app.active_window]
            .panes
            .get(&pane)
            .and_then(crate::host::pane::Pane::as_view)
            .is_some_and(|view| {
                view.semantic_state().nodes.iter().any(|node| {
                    node.label.as_deref() == Some("Choose another entry from the list.")
                })
            })
    });
    assert_eq!(
        entry_kinds(&mon),
        other_grants,
        "Revoke removes only the ask"
    );
    // The ask is gone, so the Allow item that named it is retired (stint 1383).
    assert!(permission_changes(&mon).is_empty());

    // Back to the list, and resolve Reload before the denial exists.
    click_permissions_node(&mut h, pane, "Back", &back_before_revoke);
    pump_until(&mut h, |h| permissions_button(h, pane, "Reload").is_some());
    let reload_before_poll =
        permissions_button(&h, pane, "Reload").expect("Reload before poll");

    // (a) Ask again and Allow on a stored denial: Needs you items only.
    mon.set_now_for_test(now - 1);
    let to_deny = admit_probe(&mon, &workspace, "call-deny", "probe.denied");
    mon.approve_pending(&to_deny, ApprovalChoice::DenyAlways)
        .unwrap();
    mon.set_now_for_test(now);
    let deny = entry_kinds(&mon)
        .into_iter()
        .find(|(_, kind)| kind == "deny")
        .expect("stored denial")
        .0;
    // Stored decisions stamp the wall clock rather than the monitor's test
    // clock. Give this fixture denial the same deterministic row ordering.
    let mut records = mon.grant_store().records().to_vec();
    records
        .iter_mut()
        .find(|record| record.grant_id == deny)
        .unwrap()
        .created_at = now - 1;
    mon.seed_grants_for_test(records, TestGrantSeed::ReplaceLive);
    // Let the poll add the denial row between resolving Reload and its click:
    // Reload must keep its identity across that rebuild (hosted run 47605332017).
    let denial_listed = |h: &mut HostHarness| {
        h.app.windows[h.app.active_window]
            .panes
            .get(&pane)
            .and_then(crate::host::pane::Pane::as_view)
            .is_some_and(|view| {
                view.semantic_state()
                    .nodes
                    .iter()
                    .any(|node| node.role == "list_item"
                        && node.label.as_deref().is_some_and(|label| label.starts_with("probe.denied  deny")))
            })
    };
    pump_until(&mut h, denial_listed);
    click_permissions_node(&mut h, pane, "Reload", &reload_before_poll);
    pump_until(&mut h, denial_listed);
    // The removed selection stays cleared across polls. Choose the denial
    // explicitly before opening it instead of inheriting its old row position.
    let first_row = h.app.windows[h.app.active_window]
        .panes
        .get(&pane)
        .and_then(crate::host::pane::Pane::as_view)
        .unwrap()
        .semantic_state()
        .nodes
        .into_iter()
        .find(|node| node.role == "list_item")
        .and_then(|node| node.r#ref)
        .expect("permission list row ref");
    // A node click on a list row delivers that row's own action.
    // Raw synthetic KeyPane input to Permissions is intentionally refused.
    click_permissions_node(&mut h, pane, "select-denial", &first_row);
    pump_until(&mut h, |h| {
        h.app.windows[h.app.active_window]
            .panes
            .get(&pane)
            .and_then(crate::host::pane::Pane::as_view)
            .is_some_and(|view| {
                view.semantic_state()
                    .nodes
                    .iter()
                    .any(|node| node.role == "list_item" && node.selected)
            })
    });
    node_click_permissions_button(&mut h, pane, "Open");
    node_click_permissions_button(&mut h, pane, "Ask again");
    pump_until(&mut h, |_| permission_changes(&mon).len() == 1);
    node_click_permissions_button(&mut h, pane, "Allow");
    pump_until(&mut h, |_| permission_changes(&mon).len() == 2);
    let unchanged = entry_kinds(&mon);
    let mut expected = other_grants.clone();
    expected.push((deny.clone(), "deny".to_string()));
    expected.sort();
    let mut actual = unchanged.clone();
    actual.sort();
    assert_eq!(actual, expected);
    let allow_item = permission_changes(&mon)
        .into_iter()
        .find(|id| {
            mon.host_records().questions(true).iter().any(|row| {
                &row.id == id && row.run_tag.as_deref() == Some(&format!("allow:{deny}"))
            })
        })
        .expect("allow-the-denial item");

    // (b) The item cannot be approved by any synthetic route on its surface.
    h.app.sync_attention_queue();
    assert!(h.app.open_decision_overlay_for_ask(&allow_item));
    h.run_frames(2);
    let approve = h
        .app
        .approval_buttons
        .iter()
        .find(|b| b.pending_request_id == allow_item && b.label == "Approve")
        .map(|b| {
            egui::pos2(
                (b.bounds[0] + b.bounds[2]) / 2.0,
                (b.bounds[1] + b.bounds[3]) / 2.0,
            )
        })
        .expect("overlay Approve button");
    let (win, tile) = h.app.find_pane_in_any_window(pane).expect("pane tile");
    let origin = h.app.windows[win]
        .tree
        .tiles
        .rect(tile)
        .expect("pane rect")
        .min;
    let rel = approve - origin;
    let undecided = |h: &HostHarness, route: &str| {
        assert!(
            mon.host_records()
                .questions(true)
                .iter()
                .any(|row| row.id == allow_item),
            "{route}: the Needs you item was resolved"
        );
        assert_eq!(entry_kinds(&mon), unchanged, "{route}: a grant changed");
        assert!(
            h.app.attention_queue.decision_overlay.is_some(),
            "{route}: overlay closed"
        );
    };
    let respond = |name: &str| crate::testing::reply::expect(&format!("synthetic-{name}"));
    let routes: Vec<(&str, HostRequest)> = vec![
        (
            "click_pane",
            HostRequest::ClickPane {
                pane_id: pane,
                x: rel.x,
                y: rel.y,
                button: Some("left".into()),
                response_file: Some(respond("click")),
            },
        ),
        (
            "drag_pane",
            HostRequest::DragPane {
                pane_id: pane,
                from: Some([rel.x, rel.y]),
                from_node: None,
                to: Some([rel.x, rel.y]),
                to_node: None,
                steps: Some(1),
                button: Some("left".into()),
                response_file: Some(respond("drag")),
            },
        ),
        (
            "host_key_1",
            HostRequest::HostKey {
                key: "1".into(),
                response_file: respond("host-key-1"),
            },
        ),
        (
            "host_key_enter",
            HostRequest::HostKey {
                key: "enter".into(),
                response_file: respond("host-key-enter"),
            },
        ),
        (
            "key_pane_1",
            HostRequest::KeyPane {
                pane_id: pane,
                key: "1".into(),
                response_file: Some(respond("key-pane-1")),
            },
        ),
        (
            "key_pane_enter",
            HostRequest::KeyPane {
                pane_id: pane,
                key: "enter".into(),
                response_file: Some(respond("key-pane-enter")),
            },
        ),
        (
            "send_pane_action_allow",
            HostRequest::SendPaneAction {
                pane_id: pane,
                action: "permissions:allow".into(),
                args: Vec::new(),
                response_file: Some(respond("action-allow")),
            },
        ),
        (
            "send_pane_action_reset",
            HostRequest::SendPaneAction {
                pane_id: pane,
                action: "permissions:reset".into(),
                args: Vec::new(),
                response_file: Some(respond("action-reset")),
            },
        ),
    ];
    for (route, request) in routes {
        h.inject_ipc(request);
        h.run_frames(4);
        undecided(&h, route);
    }
    let node = permissions_button(&h, pane, "Allow").expect("Allow node behind the overlay");
    h.inject_node_click(pane, &node, Some(respond("node")));
    h.run_frames(4);
    undecided(&h, "click_pane_node");
    // Let any guest reply to the routes above land, then re-check.
    let settle = Instant::now();
    while settle.elapsed() < Duration::from_millis(1500) {
        h.run_frames(1);
        std::thread::sleep(Duration::from_millis(10));
    }
    undecided(&h, "after guest replies");

    // Not vacuous: a desktop click on the same button approves the widening.
    h.app.synthetic_input_frame = false;
    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events: vec![
            egui::Event::PointerMoved(approve),
            egui::Event::PointerButton {
                pos: approve,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: approve,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        ..Default::default()
    });
    pump_until(&mut h, |_| {
        !mon.host_records()
            .questions(true)
            .iter()
            .any(|row| row.id == allow_item)
    });
    assert!(
        entry_kinds(&mon)
            .iter()
            .any(|(id, kind)| id != &other_grants[0].0 && kind == "allow"),
        "the desktop click applied the allow"
    );
}

// ── Stint 1569: Needs-you retirement edges left untested by stint 1383 ─────

fn agent_widen(mon: &PermissionMonitor, ask: &str) -> String {
    let caller = crate::broker::gate::PermissionCaller {
        revoke_scope: crate::broker::gate::RevokeScope::Own,
        owner: crate::broker::principal::RecordOwner::stored(
            crate::broker::ActorType::Agent,
            "agent:synthetic-probe",
        ),
    };
    match mon.mutate_entry(ask, "allow", &caller) {
        crate::broker::gate::PermissionMutation::NeedsYou { needs_you_id, .. } => needs_you_id,
        other => panic!("an agent's allow files a widen item: {other:?}"),
    }
}

fn resolution_of(
    mon: &PermissionMonitor,
    id: &str,
) -> Option<crate::broker::gate::NeedsYouResolution> {
    mon.host_records()
        .question(id)
        .expect("item record")
        .resolution
}

/// Approving the ask itself retires the agent's pending "allow" item for it
/// at once (no sweep runs), and the grant the approval minted is kept.
#[test]
fn approving_an_ask_retires_its_permission_change_and_keeps_the_grant() {
    use crate::broker::gate::{NeedsYouResolution, ResolveSurface};
    let workspace = tempfile::tempdir().unwrap();
    let mon = PermissionMonitor::ephemeral();
    let ask = admit_probe(&mon, workspace.path(), "call-granted", "probe.granted");
    let widen = agent_widen(&mon, &ask);

    mon.approve_pending(&ask, ApprovalChoice::Always).unwrap();

    assert!(
        mon.host_records()
            .open()
            .iter()
            .all(|row| row.kind != crate::broker::gate::NeedsYouKind::PermissionChange),
        "the ask was granted, so its widen item is retired immediately"
    );
    assert_eq!(
        resolution_of(&mon, &widen),
        Some(NeedsYouResolution::Retired)
    );
    let grant = mon
        .host_records()
        .entries()
        .into_iter()
        .find(|entry| entry.kind == "allow")
        .expect("the approval's grant is kept")
        .id;
    // Settling the retired item afterwards changes nothing either.
    let receipt = mon
        .resolve_needs_you_from(&widen, true, ResolveSurface::Desktop)
        .expect("a retired item returns its receipt");
    assert!(receipt.already);
    assert_eq!(receipt.resolution, NeedsYouResolution::Retired);
    assert!(mon
        .host_records()
        .entries()
        .iter()
        .any(|entry| entry.id == grant));
    assert!(matches!(
        mon.admit(AdmitRequest {
            call_id: "call-granted-again",
            tool: "probe.granted",
            input_json: "{}",
            principal: &crate::broker::principal::Principal::agent("agent:synthetic-probe")
                .expect("named agent"),
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: workspace.path(),
            context_id: 1,
            package_id: "synthetic-probe",
            instance_id: 1,
            target_type: TargetType::HostTool,
        }),
        Admission::Proceed { .. }
    ));
}

/// Revoke an ask, repeat the same request: the new ask gets a new id and a
/// new widen item. The old, retired item id can neither authorize nor close
/// the new ask or its item, from either answer.
#[test]
fn a_retired_permission_change_id_cannot_settle_a_repeated_ask() {
    use crate::broker::gate::{
        NeedsYouResolution, PermissionCaller, PermissionMutation, ResolveSurface,
    };
    let workspace = tempfile::tempdir().unwrap();
    let mon = PermissionMonitor::ephemeral();
    let first = admit_probe(&mon, workspace.path(), "call-reask", "probe.reask");
    let old_widen = agent_widen(&mon, &first);
    let human = PermissionCaller {
        revoke_scope: crate::broker::gate::RevokeScope::Any,
        owner: crate::broker::principal::RecordOwner::Host("human".into()),
    };
    let revoked = mon.mutate_entry(&first, "revoke", &human);
    assert!(
        matches!(revoked, PermissionMutation::Applied { .. }),
        "{revoked:?}"
    );
    // `open_needs_you` only reads; `get_needs_you` sweeps and would retire it.
    assert!(
        mon.host_records()
            .open()
            .iter()
            .all(|row| row.id != old_widen),
        "the revoke itself retires the item"
    );
    assert_eq!(
        resolution_of(&mon, &old_widen),
        Some(NeedsYouResolution::Retired)
    );

    let second = admit_probe(&mon, workspace.path(), "call-reask", "probe.reask");
    assert_ne!(second, first, "a repeated request is a fresh ask");
    let new_widen = agent_widen(&mon, &second);
    assert_ne!(new_widen, old_widen, "a fresh ask files a fresh item");
    assert_eq!(permission_changes(&mon), vec![new_widen.clone()]);

    for approve in [true, false] {
        let receipt = mon
            .resolve_needs_you_from(&old_widen, approve, ResolveSurface::Desktop)
            .expect("a retired item returns its receipt");
        assert!(receipt.already, "approve={approve}");
        assert_eq!(receipt.resolution, NeedsYouResolution::Retired);
        assert!(
            mon.host_records().pending_id(&second).is_some(),
            "approve={approve}: the new ask is still pending"
        );
        assert_eq!(
            resolution_of(&mon, &new_widen),
            None,
            "approve={approve}: the new item is open"
        );
        assert!(
            !entry_kinds(&mon).iter().any(|(_, kind)| kind == "allow"),
            "approve={approve}: no grant minted"
        );
    }
}

/// Round 3 item 3c: a credential carries the context it was issued in, never
/// proof that its pane still exists. A plugin call authenticated by the
/// credential of a pane that has closed is refused before it reaches the
/// broker, even though the credential names a real context (stint 1632).
#[test]
fn launch_plan_credential_of_a_closed_pane_cannot_call_a_plugin() {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    let _chess = h.launch_bundled_view("chess", &[]);
    let (closed, credential, closed_pid) = terminal_caller(&mut h);
    let op = format!("gate-{}-closed", uuid::Uuid::new_v4());
    let live = socket_call(
        &mut h,
        Some(&credential),
        &[closed_pid],
        play(0, &op, "e2e4", "game-1"),

    );
    assert_eq!(
        live["error_code"], "permission_required",
        "a live pane reaches the broker: {live}"
    );
    h.app.close_pane_by_id(closed);
    assert!(h.app.find_pane_in_any_window(closed).is_none());
    // Its process no longer names a pane, so the credential names nobody.
    let body = socket_call(
        &mut h,
        Some(&credential),
        &[closed_pid],
        play(0, &op, "e2e4", "game-1"),

    );
    assert_eq!(body["error_code"], "permission_denied", "{body}");
    assert!(
        !body.to_string().contains("output"),
        "refused as a dead pane, not by the broker: {body}"
    );
}

/// Stint 2095: a checkout of bundled chess with `[plugin] id` and its view
/// prefix renamed to `chess-dev` runs as its own plugin. Its hard-coded
/// `chess.*` tool names register under `chess-dev`, and a grant bundled chess
/// holds for the same caller does not reach it.
#[test]
fn a_bundled_checkout_under_a_dev_id_runs_with_its_own_empty_grants() {
    let mut h = HostHarness::new();
    isolate_tool_context(&mut h);
    let bundled = h.launch_bundled_view("chess", &[]);
    let mon = monitor();
    let (_caller, credential, caller_pid) = terminal_caller(&mut h);
    let state = |h: &mut HostHarness, plugin: &str, pane: u64| -> serde_json::Value {
        let reply = socket_call_reply(
            h,
            Some(&credential),
            &[caller_pid],
            (plugin, "chess.state"),
            Some(pane),
            serde_json::json!({}),
        );
        crate::testing::reply::json(&reply)
    };
    let asked = state(&mut h, "chess", bundled);
    assert_eq!(asked["error_code"], "permission_required", "{asked}");
    mon.approve_pending(
        asked["pending_request_id"].as_str().unwrap(),
        ApprovalChoice::Session,
    )
    .unwrap();
    let granted = state(&mut h, "chess", bundled);
    assert_eq!(granted["output"]["revision"], 0, "{granted}");

    let dev = tempfile::tempdir().unwrap();
    let checkout = crate::cli::install_host::test_support::extract_bundled("chess", dev.path());
    let manifest_path = checkout.join("manifest.toml");
    let mut manifest: toml_edit::DocumentMut = std::fs::read_to_string(&manifest_path)
        .unwrap()
        .parse()
        .unwrap();
    manifest["plugin"]["id"] = toml_edit::value("chess-dev");
    for view in manifest["contributes"]["views"]
        .as_array_of_tables_mut()
        .unwrap()
        .iter_mut()
    {
        let renamed = view["id"]
            .as_str()
            .unwrap()
            .replacen("chess.", "chess-dev.", 1);
        view["id"] = toml_edit::value(renamed);
    }
    std::fs::write(&manifest_path, manifest.to_string()).unwrap();
    h.trust_plugin_folder(dev.path());

    let before = h.state().open_panes;
    let workspace = h.workspace_root();
    h.app
        .launch_view_by_path_with_layout(
            &checkout.to_string_lossy(),
            Some("split_h".to_string()),
            Some(workspace),
            &[],
        )
        .expect("the renamed checkout opens");
    let dev_pane = h
        .state()
        .open_panes
        .into_iter()
        .find(|id| !before.contains(id))
        .expect("a dev pane");
    h.wait_for_first_render(dev_pane);
    h.wait_for_exposed_tools(dev_pane);
    let identity = h
        .app
        .windows
        .iter()
        .find_map(|window| window.panes.get(&dev_pane))
        .and_then(crate::host::pane::Pane::as_view)
        .expect("a view pane")
        .tool_identity();
    assert_eq!(identity, "chess-dev");

    let asked = state(&mut h, "chess-dev", dev_pane);
    assert_eq!(asked["error_code"], "permission_required", "{asked}");
    mon.approve_pending(
        asked["pending_request_id"].as_str().unwrap(),
        ApprovalChoice::Session,
    )
    .unwrap();
    let ran = state(&mut h, "chess-dev", dev_pane);
    assert_eq!(ran["output"]["revision"], 0, "{ran}");
    log::info!("permission_gate: chess-dev checkout ran chess.state under its own id");

    // The live provider owns the captured package until a successful reload.
    // An edit on disk cannot retarget a grant or a registration.
    h.app.hot_reload.unwatch(dev_pane);
    let package = crate::host::plugin_admission::package_of_dir_for_test(&checkout);
    assert!(mon.grant_store().records().iter().any(|row| {
        row.target_type == TargetType::PluginConnector
            && row.instance_id == Some(dev_pane)
            && row.package_id == package
    }));
    std::fs::write(&manifest_path, "invalid manifest").unwrap();
    assert!(!h.app.reload_view_pane(dev_pane, "failed reload"));
    assert!(tool_dispatch::pane_has_registered_tools(dev_pane));
    std::fs::write(&manifest_path, manifest.to_string()).unwrap();
    std::fs::write(checkout.join("edited.py"), "# changed image\n").unwrap();
    let still_running = state(&mut h, "chess-dev", dev_pane);
    assert_eq!(still_running["output"]["revision"], 0, "{still_running}");
    assert!(h.app.reload_view_pane(dev_pane, "tool provider changed"));
    assert!(!tool_dispatch::pane_has_registered_tools(dev_pane));
    h.wait_for_exposed_tools(dev_pane);
    let replacement = state(&mut h, "chess-dev", dev_pane);
    assert_eq!(replacement["error_code"], "permission_required", "{replacement}");
}
