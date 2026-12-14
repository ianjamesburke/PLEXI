use super::*;
use crate::broker::caller::{PeerWitness, RequestOrigin};
use crate::host::voice::probe;
use crate::release::{set_test_experiments, ReleaseFeature};

fn enabled() -> crate::release::TestExperimentsGuard {
    set_test_experiments(&[ReleaseFeature::VoiceSpeak, ReleaseFeature::Assistant])
}

fn request(token: &str) -> HostRequest {
    HostRequest::SubmitAssistantTurn {
        text: "give a short answer".into(),
        request_id: "voice-request".into(),
        response_file: token.into(),
        pane_id: None,
        context_id: None,
        conversation_id: None,
        join_desktop: true,
        voice: true,
        status_for: None,
        client: None,
        kind: None,
    }
}

fn outside(h: &mut HostHarness, make: impl FnOnce(&str) -> HostRequest) -> serde_json::Value {
    let token = response_token();
    h.inject_socket(
        make(&token),
        Some(PeerWitness::for_live_pids(&[std::process::id()])),
    );
    serde_json::from_str(&pump_until_reply(h, &token)).unwrap()
}

#[test]
fn only_explicit_desktop_voice_speaks_and_a_socket_stop_cancels() {
    let _flags = enabled();
    let mut h = HostHarness::new();
    let logs = crate::testing::test_log::capture();
    let probe = probe();
    let broker = Arc::new(ReplyBroker {
        reply: "Secret sentence. Next!".into(),
        error: None,
        calls: AtomicUsize::new(0),
    });
    h.add_assistant_pane_with_broker(0, broker.clone());
    let invalid = outside(&mut h, |token| {
        let mut cmd = request(token);
        if let HostRequest::SubmitAssistantTurn { join_desktop, .. } = &mut cmd {
            *join_desktop = false;
        }
        cmd
    });
    assert_eq!(invalid["state"], "failed");
    assert_eq!(broker.calls.load(Ordering::SeqCst), 0);
    let typed = outside(&mut h, |token| {
        let mut cmd = request(token);
        if let HostRequest::SubmitAssistantTurn { voice, client, .. } = &mut cmd {
            *voice = false;
            *client = Some("voice".into());
        }
        cmd
    });
    assert_eq!(typed["state"], "succeeded");
    probe.wait_idle();
    assert!(probe.sentences().is_empty());
    probe.hold(true);
    let result = outside(&mut h, request);
    assert_eq!(result["state"], "succeeded");
    assert_eq!(result["reply"], "Secret sentence. Next!");
    probe.wait_started(1);
    let stop = outside(&mut h, |token| HostRequest::StopSpeaking {
        response_file: token.into(),
    });
    assert_eq!(stop["ok"], true);
    probe.wait_idle();
    assert_eq!(probe.cancelled(), 1);
    assert_eq!(probe.sentences(), ["Secret sentence."]);
    assert!(!logs
        .lines()
        .iter()
        .any(|line| line.contains("Secret sentence")));
}

#[test]
fn actual_waiter_survives_ack_and_only_its_final_answer_speaks() {
    let _flags = enabled();
    let mut h = HostHarness::new();
    let pane = h.add_assistant_pane_with_broker(0, Arc::new(AskingBroker));
    let ack = outside(&mut h, request);
    assert_eq!(ack["state"], "waiting_for_permission", "{ack}");
    let turn = ack["turn_id"].as_str().unwrap();
    assert!(probe().sentences().is_empty());
    h.assistant_mut(pane)
        .resolve_permission(PermissionChoice::AllowOnce);
    for _ in 0..2 {
        let answer = poll_until_settled(&mut h, turn);
        assert_eq!(answer["turn_id"], turn);
        assert_eq!(answer["reply"], "approved-reply");
    }
    probe().wait_idle();
    assert_eq!(probe().sentences(), ["approved-reply"]);
}

#[test]
fn stop_while_waiting_prevents_playback_and_a_busy_turn_cannot_be_joined() {
    let _flags = enabled();
    let mut h = HostHarness::new();
    let pane = h.add_assistant_pane_with_broker(0, Arc::new(AskingBroker));
    let ack = outside(&mut h, request);
    assert_eq!(ack["state"], "waiting_for_permission");
    assert_eq!(outside(&mut h, request)["error"], "assistant_busy");
    let stop = outside(&mut h, |token| HostRequest::StopSpeaking {
        response_file: token.into(),
    });
    assert_eq!(stop["ok"], true);
    h.assistant_mut(pane)
        .resolve_permission(PermissionChoice::AllowOnce);
    let answer = poll_until_settled(&mut h, ack["turn_id"].as_str().unwrap());
    assert_eq!(answer["reply"], "approved-reply");
    probe().wait_idle();
    assert!(probe().sentences().is_empty());
}

#[test]
fn failed_turn_and_agent_or_guest_requests_are_silent() {
    let _flags = enabled();
    let mut h = HostHarness::new();
    let broker = Arc::new(ReplyBroker {
        reply: "unheard".into(),
        error: Some("provider failed".into()),
        calls: AtomicUsize::new(0),
    });
    h.add_assistant_pane_with_broker(0, broker.clone());
    let terminal = h.add_focused_terminal();
    h.app.windows[0]
        .panes
        .get_mut(&terminal)
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap()
        .agent_harness = Some("pi".into());
    let agent = h.origin_from_pane(terminal);
    for origin in [
        agent,
        RequestOrigin::InjectedInput(Some(terminal)),
        RequestOrigin::SpawnQueue,
        RequestOrigin::PluginGuest(crate::broker::principal::PluginInstance::in_pane(
            "actor", terminal,
        )),
    ] {
        let token = response_token();
        h.app
            .handle_pane_ipc_request(origin.clone(), request(&token));
        assert_eq!(
            crate::testing::reply::json(&token)["error"],
            "permission_denied"
        );
        let token = response_token();
        h.app.handle_pane_ipc_request(
            origin,
            HostRequest::StopSpeaking {
                response_file: token.clone(),
            },
        );
        assert_eq!(
            crate::testing::reply::json(&token)["error"],
            "permission_denied"
        );
    }
    assert_eq!(broker.calls.load(Ordering::SeqCst), 0);
    let result = outside(&mut h, request);
    assert_eq!(result["state"], "failed");
    assert_eq!(result["error"], "provider failed");
    probe().wait_idle();
    assert!(probe().sentences().is_empty());
}

fn replying(text: &str) -> Arc<ReplyBroker> {
    Arc::new(ReplyBroker {
        reply: text.into(),
        error: None,
        calls: AtomicUsize::new(0),
    })
}

#[test]
fn spoken_turn_uses_resolved_assistant_and_polls_its_owner_after_focus_changes() {
    let _flags = enabled();
    let mut h = HostHarness::new();
    let anchor = h.add_test_pane();
    let first = replying("wrong workspace");
    let a = h.add_assistant_pane_with_broker(0, first.clone());
    assert!(h.app.wrap_panes_to_subcontext(&[anchor], anchor, None));
    let win = h.app.active_window;
    assert_ne!(win, 0);
    let context = h.app.windows[win].context_id;
    assert_ne!(context, h.app.windows[0].context_id);
    let b = h.add_assistant_pane_with_broker(win, Arc::new(AskingBroker));

    let ack = outside(&mut h, request);
    assert_eq!(first.calls.load(Ordering::SeqCst), 0, "{ack}");
    assert_eq!(ack["state"], "waiting_for_permission");
    assert_eq!(ack["pane_id"], b);
    let turn = ack["turn_id"].as_str().unwrap();
    h.app.switch_workspace(0);
    assert_eq!(h.app.active_window, 0);
    let read = |h: &mut HostHarness, pane, ctx| {
        outside(h, |token| HostRequest::SubmitAssistantTurn {
            text: String::new(),
            request_id: "poll".into(),
            response_file: token.into(),
            pane_id: Some(pane),
            context_id: Some(ctx),
            conversation_id: None,
            join_desktop: false,
            voice: false,
            status_for: Some(turn.into()),
            client: None,
            kind: None,
        })
    };
    assert_eq!(
        read(&mut h, a, context)["error"],
        "assistant_pane_not_found"
    );
    h.assistant_mut(b)
        .resolve_permission(PermissionChoice::AllowOnce);
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    loop {
        let answer = read(&mut h, b, context);
        if answer["state"] != "waiting_for_permission" {
            assert_eq!(answer["reply"], "approved-reply", "{answer}");
            break;
        }
        assert!(Instant::now() < deadline);
    }
    let other = h.app.windows[0].context_id;
    assert_eq!(read(&mut h, a, other)["state"], "failed");
    probe().wait_idle();
    assert_eq!(probe().sentences(), ["approved-reply"]);
}

fn disable_assistant(h: &mut HostHarness) {
    let reply = outside(h, |token| HostRequest::Experiments {
        op: "disable".into(),
        name: Some("assistant".into()),
        response_file: token.into(),
    });
    assert_eq!(reply["status"], "applied", "{reply}");
}

#[test]
fn disabling_assistant_retires_waiting_speech_even_if_reenabled_before_completion() {
    let _flags = enabled();
    let mut h = HostHarness::new();
    let pane = h.add_assistant_pane_with_broker(0, Arc::new(AskingBroker));
    let ack = outside(&mut h, request);
    assert_eq!(ack["state"], "waiting_for_permission");
    // The harness flags remain enabled, so a live gate alone cannot pass this test.
    disable_assistant(&mut h);
    h.assistant_mut(pane)
        .resolve_permission(PermissionChoice::AllowOnce);
    let answer = poll_until_settled(&mut h, ack["turn_id"].as_str().unwrap());
    assert_eq!(answer["reply"], "approved-reply");
    probe().wait_idle();
    assert!(probe().sentences().is_empty(), "{:?}", probe().sentences());
}

#[test]
fn disabling_assistant_interrupts_current_and_discards_queued_speech() {
    let _flags = enabled();
    let mut h = HostHarness::new();
    h.add_assistant_pane_with_broker(0, replying("First. Never."));
    let voice = probe();
    voice.hold(true);
    assert_eq!(outside(&mut h, request)["state"], "succeeded");
    voice.wait_started(1);
    assert_eq!(outside(&mut h, request)["state"], "succeeded");
    disable_assistant(&mut h);
    voice.wait_idle();
    assert_eq!(voice.cancelled(), 1);
    assert_eq!(voice.sentences(), ["First."]);
}

#[test]
fn oversized_voice_reply_preserves_text_result_and_logs_only_refusal_reason() {
    let _flags = enabled();
    let mut h = HostHarness::new();
    let logs = crate::testing::test_log::capture();
    let reply = "secret☃".repeat(1024);
    h.add_assistant_pane_with_broker(0, replying(&reply));
    assert_eq!(outside(&mut h, request)["reply"], reply);
    probe().wait_idle();
    assert!(probe().sentences().is_empty());
    assert!(logs
        .lines()
        .iter()
        .any(|line| line.contains("voice_speak: final reply skipped reason=invalid length")));
    assert!(!logs.lines().iter().any(|line| line.contains("secret☃")));
}
