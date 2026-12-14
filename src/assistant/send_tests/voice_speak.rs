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
