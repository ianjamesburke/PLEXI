use crate::app::ui_mailbox::{EguiWake, UiMailbox};
use crate::host::event_subscriptions::ConsentChoice;
use crate::testing::HostHarness;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

pub(super) struct Connection {
    socket: UnixStream,
    lines: mpsc::Receiver<String>,
    server: Option<std::thread::JoinHandle<()>>,
}

impl Connection {
    /// A stream frame from the shell of its `from_pane_id`: the kernel names
    /// the caller, so the field is the fixture's and never reaches the wire.
    pub(super) fn open(h: &mut HostHarness, mut request: Value) -> Self {
        let caller = request
            .as_object_mut()
            .and_then(|fields| fields.remove("from_pane_id"))
            .and_then(|pane| pane.as_u64())
            .expect("a consumer request names its calling pane");
        let peer = crate::broker::caller::PeerWitness::for_live_pids(&[h.shell_pid(caller)]);
        let wake = Arc::new(EguiWake::new(h.app.ctx.clone()));
        let (subscribe, rx) = UiMailbox::channel(wake.clone(), "consumer-test");
        h.app.event_subscribe_rx = rx;
        let (publish, rx) = UiMailbox::channel(wake, "consumer-publish-test");
        h.app.event_publish_rx = rx;
        let ipc = h.ipc_tx.clone();
        let (mut socket, server) = UnixStream::pair().unwrap();
        let trace_profile = crate::config::config_dir();
        let thread = std::thread::spawn(move || {
            crate::app::handle_socket_connection(
                &trace_profile,
                server,
                ipc,
                subscribe,
                publish,
                Some(peer),
            );
        });
        writeln!(socket, "{request}").unwrap();
        let input = socket.try_clone().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(input).lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            socket,
            lines,
            server: Some(thread),
        }
    }

    pub(super) fn next(&self, h: &mut HostHarness) -> Value {
        let until = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        loop {
            h.hidden_frame();
            while let Some(consent) = h.app.pending_event_consents.pop_front() {
                h.app
                    .host_subscriptions
                    .resolve_consent(consent, ConsentChoice::AllowOnce);
            }
            if let Ok(line) = self.lines.try_recv() {
                return serde_json::from_str(&line).unwrap();
            }
            assert!(
                Instant::now() < until,
                "host did not return a consumer record"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        if let Some(thread) = self.server.take() {
            thread.join().unwrap();
        }
    }
}

fn report(h: &mut HostHarness, pane: u64, state: &str, event: &str) {
    h.inject_ipc(
        serde_json::from_value(json!({
            "type":"set_agent_state", "pane_id":pane, "agent":"test-provider",
            "state":state, "event":event,
        }))
        .unwrap(),
    );
    h.hidden_frame();
}

#[test]
fn pane_consumer_wait_matches_current_idle_while_hidden() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    report(&mut h, pane, "idle", "Stop");
    let connection = Connection::open(
        &mut h,
        json!({
            "type":"pane_lifecycle_wait", "pane_id":pane, "until":"idle",
            "timeout":1.0, "from_pane_id":pane,
        }),
    );
    let reply = connection.next(&mut h);
    assert_eq!(
        reply["type"], "event",
        "wait must return the matched event: {reply}"
    );
    assert_eq!(reply["payload"]["kind"], "agent_idle");
    assert_eq!(reply["payload"]["provenance"]["raw_event"], "Stop");
}

#[test]
fn pane_consumer_cli_surfaces_parse() {
    use clap::Parser;
    for args in [
        vec![
            "plexi",
            "pane",
            "wait",
            "7",
            "--until",
            "idle",
            "--timeout",
            "1",
        ],
        vec!["plexi", "pane", "events", "--follow", "--pane", "7"],
    ] {
        assert!(
            crate::cli::args::Cli::try_parse_from(&args).is_ok(),
            "missing CLI surface: {args:?}"
        );
    }
}

pub(super) fn wait_request(pane: u64, caller: u64, predicate: &str, timeout: f64) -> Value {
    json!({"type":"pane_lifecycle_wait", "pane_id":pane, "from_pane_id":caller,
        "until":predicate, "timeout":timeout})
}

fn close(h: &mut HostHarness, pane: u64) {
    let (window, tile) = h.app.find_pane_in_any_window(pane).unwrap();
    h.app.close_tile(window, tile);
}

pub(super) fn subscriptions(pane: u64) -> usize {
    crate::host::plugin_timeline::global()
        .lock()
        .unwrap()
        .subscriptions()
        .iter()
        .filter(|sub| sub.resource_id.as_deref() == Some(pane.to_string().as_str()))
        .count()
}

pub(super) fn pump_until(h: &mut HostHarness, mut condition: impl FnMut(&HostHarness) -> bool) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while !condition(h) {
        h.hidden_frame();
        assert!(Instant::now() < deadline, "host condition did not resolve");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn follow(h: &mut HostHarness, pane: u64) -> Connection {
    let connection = Connection::open(
        h,
        json!({"type":"pane_lifecycle_follow", "pane_id":pane, "from_pane_id":pane}),
    );
    assert_eq!(connection.next(h)["type"], "subscribed");
    connection
}

#[test]
fn pane_consumer_closed_pane_cannot_match_stale_idle() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = h.add_focused_terminal();
    report(&mut h, target, "idle", "Stop");
    close(&mut h, target);
    let connection = Connection::open(&mut h, wait_request(target, caller, "idle", 1.0));
    let reply = connection.next(&mut h);
    assert_eq!(
        reply["type"], "error",
        "closed pane must not remain ready: {reply}"
    );
}

#[test]
fn pane_consumer_retains_unknown_exit_after_close() {
    use crate::host::pane_lifecycle::{ExitStatus, PaneLifecycleEvent};
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = h.add_focused_terminal();
    h.app.emit_pane_lifecycle(
        target,
        PaneLifecycleEvent::Exited {
            status: ExitStatus::Unknown,
        },
    );
    close(&mut h, target);
    let connection = Connection::open(&mut h, wait_request(target, caller, "exited", 1.0));
    let reply = connection.next(&mut h);
    assert_eq!(reply["payload"]["kind"], "exited", "{reply}");
    assert_eq!(reply["payload"]["status"], "unknown");
}

#[test]
fn pane_consumer_retains_exit_code_signal_and_keeps_provider_stop_separate() {
    use crate::host::pane_lifecycle::{ExitStatus, PaneLifecycleEvent};
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();

    for (status, expected) in [
        (ExitStatus::Code(0), json!({"code": 0})),
        (ExitStatus::Code(23), json!({"code": 23})),
        (ExitStatus::Signal(9), json!({"signal": 9})),
        (ExitStatus::Unknown, json!("unknown")),
    ] {
        let target = h.add_focused_terminal();
        for provider_event in ["Stop", "StopFailure", "SessionEnd"] {
            report(&mut h, target, "idle", provider_event);
        }
        let no_exit_yet = Connection::open(&mut h, wait_request(target, caller, "exited", 0.05));
        let pre_exit_reply = no_exit_yet.next(&mut h);
        assert_eq!(
            pre_exit_reply["type"], "timeout",
            "provider Stop/StopFailure/SessionEnd must never satisfy exited: {pre_exit_reply}"
        );
        drop(no_exit_yet);

        h.app
            .emit_pane_lifecycle(target, PaneLifecycleEvent::Exited { status });
        close(&mut h, target);

        let connection = Connection::open(&mut h, wait_request(target, caller, "exited", 1.0));
        let reply = connection.next(&mut h);
        assert_eq!(reply["payload"]["kind"], "exited", "{reply}");
        assert_eq!(reply["payload"]["status"], expected);
    }
}

#[test]
fn pane_consumer_failure_and_session_end_invalidate_idle() {
    for event in ["StopFailure", "SessionEnd", "UserPromptSubmit"] {
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        report(&mut h, pane, "idle", "Stop");
        report(
            &mut h,
            pane,
            if event == "UserPromptSubmit" {
                "working"
            } else {
                "idle"
            },
            event,
        );
        let connection = Connection::open(&mut h, wait_request(pane, pane, "idle", 0.1));
        assert_eq!(
            connection.next(&mut h)["type"],
            "timeout",
            "stale idle matched after {event}"
        );
    }
}

#[test]
fn pane_consumer_follow_connections_do_not_steal_or_cancel_each_other() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let first = follow(&mut h, pane);
    let second = follow(&mut h, pane);
    assert_eq!(subscriptions(pane), 2);
    report(&mut h, pane, "blocked", "PermissionRequest");
    let a = first.next(&mut h);
    let b = second.next(&mut h);
    assert_eq!(a["event_id"], b["event_id"]);
    assert_eq!(a["payload"]["reason"], "permission-prompt");
    assert_ne!(a["subscription_id"], b["subscription_id"]);
    drop(first);
    assert_eq!(subscriptions(pane), 1);
    report(&mut h, pane, "blocked", "UsageLimit");
    assert_eq!(second.next(&mut h)["payload"]["reason"], "usage-limit");
    drop(second);
    assert_eq!(subscriptions(pane), 0);
}

#[test]
fn publish_consent_disconnect_removes_card_without_declaring() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let connection = Connection::open(
        &mut h,
        json!({
            "type":"events_declare", "from_pane_id":pane,
            "plugin_id":"cancelled-publisher", "streams":[{"name":"cancelled.tick", "schema":{}}]
        }),
    );
    pump_until(&mut h, |h| !h.app.pending_event_consents.is_empty());
    let id = h.app.pending_event_consents[0].queue_id();
    assert!(h.app.open_decision_overlay_for_ask(&id));
    connection
        .socket
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    assert!(!h.app.pick_decision_overlay_option(1));
    h.hidden_frame();
    assert!(h.app.pending_event_consents.is_empty());
    assert!(!h.app.open_decision_overlay_for_ask(&id));
    assert!(!h.app.host_subscriptions.stream_is_declared(
        h.app.windows[0].context_id,
        "cancelled-publisher",
        "cancelled.tick"
    ));
    drop(connection);
}

#[test]
fn event_consent_closed_connection_withdraws_open_decision() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let connection = Connection::open(&mut h, wait_request(pane, pane, "blocked", 5.0));
    pump_until(&mut h, |h| !h.app.pending_event_consents.is_empty());
    h.app.sync_attention_queue();
    let id = h
        .app
        .attention_queue
        .approval_wait_for_pane(pane)
        .unwrap()
        .id
        .clone();
    assert!(h.app.open_decision_overlay_for_ask(&id));
    drop(connection);
    assert!(
        !h.app.pick_decision_overlay_option(1),
        "stale click granted"
    );
    h.hidden_frame();
    h.app.sync_attention_queue();
    assert!(h.app.attention_queue.decision_overlay.is_none());
    assert!(!h.app.open_decision_overlay_for_ask(&id));
    assert_eq!(subscriptions(pane), 0);
}

#[test]
fn event_consent_pane_grant_continues_original_wait_and_covers_next_subscription() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let connection = Connection::open(&mut h, wait_request(pane, pane, "blocked", 5.0));
    pump_until(&mut h, |h| !h.app.pending_event_consents.is_empty());
    h.app.sync_attention_queue();
    let id = h
        .app
        .attention_queue
        .approval_wait_for_pane(pane)
        .unwrap()
        .id
        .clone();
    assert!(h.app.open_decision_overlay_for_ask(&id));
    assert!(h.app.pick_decision_overlay_option(1));
    assert_eq!(subscriptions(pane), 1);
    report(&mut h, pane, "blocked", "PermissionRequest");
    assert_eq!(connection.next(&mut h)["payload"]["kind"], "agent_blocked");
    drop(connection);
    let _again = Connection::open(&mut h, wait_request(pane, pane, "idle", 5.0));
    pump_until(&mut h, |h| {
        subscriptions(pane) == 1 || !h.app.pending_event_consents.is_empty()
    });
    assert!(h.app.pending_event_consents.is_empty());
    assert_eq!(subscriptions(pane), 1);
}

#[test]
fn pane_consumer_cancel_during_consent_releases_pending_state() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let connection = Connection::open(&mut h, wait_request(pane, pane, "idle", 5.0));
    pump_until(&mut h, |h| !h.app.pending_event_consents.is_empty());
    drop(connection);
    h.hidden_frame();
    assert!(h.app.pending_event_consents.is_empty());
    assert_eq!(subscriptions(pane), 0);
}

#[test]
fn pane_consumer_denied_subscription_returns_no_record() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    report(&mut h, pane, "idle", "Stop");
    let connection = Connection::open(&mut h, wait_request(pane, pane, "idle", 2.0));
    pump_until(&mut h, |h| !h.app.pending_event_consents.is_empty());
    let consent = h.app.pending_event_consents.pop_front().unwrap();
    h.app
        .host_subscriptions
        .resolve_consent(consent, ConsentChoice::Deny);
    assert_eq!(connection.next(&mut h)["type"], "error");
    assert_eq!(subscriptions(pane), 0);
}

#[test]
fn pane_consumer_follow_preserves_terminal_event_provenance() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let connection = follow(&mut h, pane);
    for (raw, kind) in [
        ("Stop", "turn_finished"),
        ("StopFailure", "turn_failed"),
        ("SessionEnd", "session_ended"),
    ] {
        report(&mut h, pane, "idle", raw);
        let event = loop {
            let event = connection.next(&mut h);
            if event["payload"]["kind"] != "agent_idle" {
                break event;
            }
        };
        assert_eq!(event["payload"]["kind"], kind);
        assert_eq!(event["payload"]["provenance"]["raw_event"], raw);
    }
}

fn approve(h: &mut HostHarness) {
    while let Some(consent) = h.app.pending_event_consents.pop_front() {
        h.app
            .host_subscriptions
            .resolve_consent(consent, ConsentChoice::AllowOnce);
    }
}

#[test]
fn pane_consumer_pending_wait_matches_transition_and_releases_subscription() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let connection = Connection::open(&mut h, wait_request(pane, pane, "blocked", 5.0));
    pump_until(&mut h, |h| !h.app.pending_event_consents.is_empty());
    approve(&mut h);
    assert_eq!(subscriptions(pane), 1);
    report(&mut h, pane, "blocked", "PermissionRequest");
    let event = connection.next(&mut h);
    assert_eq!(event["payload"]["kind"], "agent_blocked");
    assert_eq!(event["payload"]["reason"], "permission-prompt");
    drop(connection);
    assert_eq!(subscriptions(pane), 0);
}

#[test]
fn pane_consumer_close_during_wait_returns_error_without_deadline_delay() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let pane = h.add_focused_terminal();
    let connection = Connection::open(&mut h, wait_request(pane, caller, "idle", 60.0));
    pump_until(&mut h, |h| !h.app.pending_event_consents.is_empty());
    approve(&mut h);
    close(&mut h, pane);
    assert_eq!(connection.next(&mut h)["type"], "error");
    drop(connection);
    assert_eq!(subscriptions(pane), 0);
}

fn another_context(h: &mut HostHarness, id: u64) -> u64 {
    let root = h.app.router.active().root.clone();
    h.app.router.push(crate::host::context::Context {
        name: "consumer context".into(),
        root: root.clone(),
        description: None,
        context_id: id,
        parent_id: None,
        depth: 0,
        parked: false,
    });
    h.app.windows.push(crate::host::context::Window {
        name: "consumer context".into(),
        path: root,
        tree: egui_tiles::Tree::empty(format!("consumer-{id}")),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: id,
        context_id: id,
        tree_history: Default::default(),
    });
    let pane = h.add_focused_terminal();
    let (_, tile) = h.app.find_pane_in_any_window(pane).unwrap();
    h.app.windows[0].tree.tiles.remove(tile);
    let value = h.app.windows[0].take_pane(pane).unwrap();
    let win = &mut h.app.windows[1];
    win.panes.insert(pane, value).unwrap();
    win.tree.root = Some(win.tree.tiles.insert_pane(pane));
    h.app.switch_workspace(1);
    pane
}

#[test]
fn pane_consumer_inactive_context_uses_caller_scope_and_rejects_other_context() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    // Global timeline is shared by parallel harness tests; this unfiltered
    // subscription needs its own context as well as unique pane IDs.
    h.app.router.get_mut(0).context_id = caller + 200_000;
    h.app.windows[0].context_id = caller + 200_000;
    let other = another_context(&mut h, caller + 100_000);
    assert_ne!(
        h.app.windows[h.app.active_window].context_id,
        h.app.windows[0].context_id
    );
    report(&mut h, caller, "idle", "Stop");
    let wait = Connection::open(&mut h, wait_request(caller, caller, "idle", 5.0));
    assert_eq!(wait.next(&mut h)["payload"]["kind"], "agent_idle");
    drop(wait);
    report(&mut h, other, "idle", "Stop");
    let denied = Connection::open(&mut h, wait_request(other, caller, "idle", 5.0));
    assert_eq!(denied.next(&mut h)["type"], "error");
    drop(denied);
    let stream = Connection::open(
        &mut h,
        json!({"type":"pane_lifecycle_follow", "from_pane_id":caller}),
    );
    assert_eq!(stream.next(&mut h)["type"], "subscribed");
    report(&mut h, other, "blocked", "UsageLimit");
    report(&mut h, caller, "blocked", "PermissionRequest");
    let event = stream.next(&mut h);
    assert_eq!(event["pane_id"], caller, "other context leaked: {event}");
    assert_eq!(event["payload"]["reason"], "permission-prompt");
}

#[test]
fn pane_consumer_follow_filters_resource_and_timeout_cleans_up() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let other = h.add_focused_terminal();
    let stream = follow(&mut h, caller);
    report(&mut h, other, "blocked", "UsageLimit");
    report(&mut h, caller, "blocked", "PermissionRequest");
    assert_eq!(stream.next(&mut h)["pane_id"], caller);
    drop(stream);
    let wait = Connection::open(&mut h, wait_request(caller, caller, "idle", 0.1));
    assert_eq!(wait.next(&mut h)["type"], "timeout");
    drop(wait);
    assert_eq!(subscriptions(caller), 0);
}

/// an agent whose process is gone can never become idle, so the
/// wait ends at the exit instead of at its deadline.
#[test]
fn idle_wait_ends_when_the_process_exits() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("exits.sh");
    std::fs::write(&script, "#!/bin/sh\nread line\nexit 3\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = {
        let _shell = crate::host::shell::set_test_shell_override(script.to_string_lossy());
        h.add_focused_terminal()
    };
    report(&mut h, target, "working", "UserPromptSubmit");
    let connection = Connection::open(&mut h, wait_request(target, caller, "idle", 60.0));
    let until = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while subscriptions(target) == 0 {
        assert!(Instant::now() < until, "wait never registered");
        h.hidden_frame();
        while let Some(consent) = h.app.pending_event_consents.pop_front() {
            h.app
                .host_subscriptions
                .resolve_consent(consent, ConsentChoice::AllowOnce);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    h.terminal_backend(target)
        .process_command(egui_term::BackendCommand::Write(b"\n".to_vec()));
    let reply = connection.next(&mut h);
    assert_eq!(reply["type"], "error", "{reply}");
    assert!(
        reply["message"].as_str().is_some_and(|m| m.contains("exited")),
        "{reply}"
    );
}

/// the host deadline of `pane wait` is bounded and typed.
#[test]
fn idle_wait_on_a_working_agent_times_out_within_its_deadline() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = h.add_focused_terminal();
    report(&mut h, target, "working", "UserPromptSubmit");
    let started = Instant::now();
    let connection = Connection::open(&mut h, wait_request(target, caller, "idle", 0.5));
    let reply = connection.next(&mut h);
    assert_eq!(reply["type"], "timeout", "{reply}");
    assert!(started.elapsed() < Duration::from_secs(4));
}

/// What a process reported before it ended is served before its exit, even
/// when both are already pending: the result wait gets the result.
#[test]
fn a_result_sent_before_the_exit_is_not_lost_to_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("exits.sh");
    std::fs::write(&script, "#!/bin/sh\nread line\nexit 3\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut h = HostHarness::new();
    let _keep = h.add_focused_terminal();
    let pane = {
        let _shell = crate::host::shell::set_test_shell_override(script.to_string_lossy());
        h.add_focused_terminal()
    };
    let reply = crate::testing::reply::expect("result");
    h.inject_ipc(
        serde_json::from_value(json!({"type":"pane_result_read","pane_id":pane,"wait":true,
            "timeout_secs":600.0,"response_file":reply}))
        .unwrap(),
    );
    h.hidden_frame();
    h.terminal_backend(pane)
        .process_command(egui_term::BackendCommand::Write(b"\n".to_vec()));
    // Hold the events back until the exit is among them, then put them back.
    let until = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    let mut held = Vec::new();
    while !held
        .iter()
        .any(|(id, event)| *id == pane && matches!(event, egui_term::PtyEvent::Exit(_)))
    {
        assert!(Instant::now() < until, "the exit was never reported");
        held.extend(h.app.pty_event_rx.try_iter());
        std::thread::sleep(Duration::from_millis(5));
    }
    for event in held {
        h.app.pty_event_tx.send(event).unwrap();
    }
    h.inject_ipc(
        serde_json::from_value(json!({"type":"pane_result_write","pane_id":pane,
            "payload":"{\"verdict\":\"PASS\"}","response_file":dir.path().join("write.json")}))
        .unwrap(),
    );
    // The frame drained IPC before this report arrived, then meets the exit.
    h.app.drain_pty_events();
    let ctx = h.app.ctx.clone();
    h.app.service_pending_result_waits(&ctx);
    let read: Value = serde_json::from_str(&crate::testing::reply::text(&reply)).unwrap();
    assert_eq!(read, json!({"turn": 1, "result": {"verdict":"PASS"}}));
}

/// A fire-and-forget sender may exit on the acknowledgement, so its request is
/// already queued when the byte is written.
#[test]
fn a_report_is_queued_before_it_is_acknowledged() {
    struct Ack(
        crate::app::ui_mailbox::MailboxReceiver<crate::app::socket_caller::PaneIpcMessage>,
        Vec<bool>,
    );
    impl Write for Ack {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.1.push(self.0.try_recv().is_ok());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl crate::app::SocketAckWriter for Ack {}
    let h = HostHarness::new();
    let wake = Arc::new(EguiWake::new(h.app.ctx.clone()));
    let (mailbox, rx) = UiMailbox::channel(wake, "ack-order");
    let mut ack = Ack(rx, Vec::new());
    crate::app::handle_socket_line(
        &json!({"type":"set_agent_state","pane_id":1,"state":"working","agent":"x"}).to_string(),
        &mailbox,
        Some(&[999_999]),
        &mut ack,
    );
    assert_eq!(
        ack.1,
        [true],
        "one acknowledgement, after the request was queued"
    );
}

/// Each opened result turn is one `turn_started` record; a second prompt
/// signal for the same turn publishes nothing (stint 2094).
#[test]
fn turn_started_is_published_once_per_opened_turn() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let done = |h: &mut HostHarness| {
        h.inject_ipc(
            serde_json::from_value(json!({"type":"agent_done","pane_id":pane,
                "result":"{}","response_file":crate::testing::reply::expect("done")}))
            .unwrap(),
        );
        h.hidden_frame();
    };
    report(&mut h, pane, "working", "UserPromptSubmit");
    done(&mut h);
    report(&mut h, pane, "working", "UserPromptSubmit");
    report(&mut h, pane, "working", "UserPromptSubmit");
    let started: Vec<Value> = crate::host::plugin_timeline::global()
        .lock()
        .unwrap()
        .events()
        .iter()
        .filter(|e| e.resource_id == pane.to_string())
        .filter_map(|e| e.payload.clone())
        .filter(|p| p["kind"] == "turn_started")
        .collect();
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0]["turn"], 2);
    assert_eq!(started[0]["provenance"]["raw_event"], "UserPromptSubmit");
}
