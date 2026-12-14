//! The packaged CPython bridge and the real broker in a disposable harness profile.
use super::consent_tests::*;
use crate::host::voice::probe;
use crate::release::{set_test_experiments, ReleaseFeature};
use crate::testing::HostHarness;
use serde_json::json;

fn plugin(dir: &std::path::Path, capability: &str, init: &str) {
    write_probe(dir, capability, &[], init);
    let path = dir.join("main.py");
    let body = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        path,
        format!("from plexi_sdk.effects import Speak, StopSpeaking\n{body}"),
    )
    .unwrap();
}

#[test]
fn voice_speak_packaged_sdk_denial_and_once_grant_do_not_leak() {
    let _flags = set_test_experiments(&[ReleaseFeature::VoiceSpeak]);
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    let cap = "voice.speak";
    plugin(dir.path(), cap, "Speak('Secret. Another sentence.')");
    let pane = launch(&mut h, dir.path());
    let pending = wait_for_prompt(&mut h, pane, cap);
    let view = monitor().host_records().pending_id(&pending).unwrap();
    assert!(!format!("{view:?}").contains("Secret"));
    press_on_prompt(&mut h, pane, egui::Key::Escape, false);
    wait_for_title(&mut h, pane, "denied:voice.speak");
    assert!(probe().sentences().is_empty());
    let pane = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, pane, cap);
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    wait_until(&mut h, "the admitted utterance", |_| {
        probe().sentences().len() == 2
    });
    assert_eq!(probe().sentences(), ["Secret.", "Another sentence."]);
    python(&mut h, pane).handle_message(json!({"type":"speak","text":"Secret. Another sentence."}));
    wait_for_prompt(&mut h, pane, cap);
    python(&mut h, pane).handle_message(json!({"type":"stop_speaking"}));
    assert!(prompt(&mut h, pane).is_none());
    assert_eq!(probe().sentences().len(), 2);
}

#[test]
fn voice_speak_rejects_forgery_and_stops_on_revoke_and_close() {
    let _flags = set_test_experiments(&[ReleaseFeature::VoiceSpeak]);
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    let cap = "voice.speak";
    let a = open_idle(&mut h, dir.path(), cap);
    let b = launch(&mut h, dir.path());
    wait_for_title(&mut h, b, "idle");
    let voice = probe();
    voice.hold(true);
    let say = json!({"type":"speak","text":"Running. Never."});
    for forged in [
        json!({"type":"speak","text":"spoof","origin":"assistant"}),
        json!({"type":"speak","text":"spoof","path":"/tmp/x"}),
        json!({"type":"speak","text":"x".repeat(8193)}),
    ] {
        python(&mut h, a).handle_message(forged);
        assert!(prompt(&mut h, a).is_none());
    }
    python(&mut h, a).handle_message(say.clone());
    wait_for_prompt(&mut h, a, cap);
    press_on_prompt(&mut h, a, egui::Key::Enter, true);
    wait_until(&mut h, "first sentence", |_| !voice.sentences().is_empty());
    python(&mut h, a).handle_message(say.clone());
    let active = python(&mut h, a).voice.ticket();
    python(&mut h, b).handle_message(json!({"type":"stop_speaking","pane_id":a}));
    python(&mut h, b).handle_message(json!({"type":"stop_speaking"}));
    assert!(active.current());
    assert_eq!(voice.cancelled(), 0);
    revoke_allow(cap);
    voice.wait_idle();
    assert_eq!(voice.cancelled(), 1);
    assert_eq!(voice.sentences(), ["Running."]);
    python(&mut h, a).handle_message(say);
    wait_for_prompt(&mut h, a, cap);
    press_on_prompt(&mut h, a, egui::Key::Enter, false);
    wait_until(&mut h, "next utterance", |_| voice.sentences().len() == 2);
    h.app.close_pane_by_id(a);
    voice.wait_idle();
    assert_eq!(voice.cancelled(), 2);
}

#[test]
fn voice_speak_assistant_disable_preserves_admitted_plugin_audio() {
    let _flags = set_test_experiments(&[ReleaseFeature::VoiceSpeak, ReleaseFeature::Assistant]);
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    let cap = "voice.speak";
    let pane = open_idle(&mut h, dir.path(), cap);
    let voice = probe();
    voice.hold(true);
    python(&mut h, pane).handle_message(json!({"type":"speak","text":"Active."}));
    wait_for_prompt(&mut h, pane, cap);
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    wait_until(&mut h, "first sentence", |_| !voice.sentences().is_empty());
    python(&mut h, pane).handle_message(json!({"type":"speak","text":"Queued."}));
    let token = crate::testing::reply::expect("disable-assistant");
    h.inject_socket(
        plexi_protocol::HostRequest::Experiments {
            op: "disable".into(),
            name: Some("assistant".into()),
            response_file: token.clone(),
        },
        Some(crate::broker::caller::PeerWitness::for_live_pids(&[
            std::process::id(),
        ])),
    );
    h.hidden_frame();
    assert_eq!(crate::testing::reply::json(&token)["status"], "applied");
    voice.hold(false);
    voice.wait_idle();
    assert_eq!(voice.cancelled(), 0);
    assert_eq!(voice.sentences(), ["Active.", "Queued."]);
}

#[test]
fn voice_speak_undeclared_guest_gets_no_ask_or_authority() {
    let _flags = set_test_experiments(&[ReleaseFeature::VoiceSpeak]);
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    plugin(dir.path(), "timer", "Speak('Hello.')");
    let pane = launch(&mut h, dir.path());
    wait_for_title(&mut h, pane, "denied:voice.speak");
    assert!(prompt(&mut h, pane).is_none());
    assert!(probe().sentences().is_empty());
}

#[test]
fn voice_speak_packaged_sdk_stop_retires_a_parked_request() {
    let _flags = set_test_experiments(&[ReleaseFeature::VoiceSpeak]);
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    plugin(
        dir.path(),
        "voice.speak",
        "Speak('Hello.'), StopSpeaking(), SetTitle('stopped')",
    );
    let pane = launch(&mut h, dir.path());
    wait_for_title(&mut h, pane, "stopped");
    assert!(prompt(&mut h, pane).is_none());
    assert!(python(&mut h, pane).consent.waiting.is_empty());
    assert!(probe().sentences().is_empty());
}

#[test]
fn voice_speak_disabled_plugin_cannot_ask() {
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    plugin(dir.path(), "voice.speak", "Speak('Hello.')");
    let pane = launch(&mut h, dir.path());
    wait_for_title(&mut h, pane, "denied:voice.speak");
    assert!(prompt(&mut h, pane).is_none());
    assert!(probe().sentences().is_empty());
}
