use super::*;

#[test]
fn voice_speak_rechecks_assistant_at_completion() {
    let _flags = crate::release::set_test_experiments(&[ReleaseFeature::VoiceSpeak]);
    let owner = Owner::default();
    assert!(owner.ticket().assistant("Disabled").is_err());
    probe().wait_idle();
    assert!(probe().sentences().is_empty());
}

#[test]
fn voice_speak_sentences_are_plain_bounded_and_ordered() {
    let _flags = crate::release::set_test_experiments(&[
        ReleaseFeature::VoiceSpeak,
        ReleaseFeature::Assistant,
    ]);
    let owner = Owner::default();
    let probe = probe();
    assert!(owner.ticket().assistant("  ").is_err());
    assert!(owner
        .ticket()
        .assistant(&"x".repeat(MAX_BYTES + 1))
        .is_err());
    owner.ticket().assistant("First. Second? Third!").unwrap();
    owner
        .ticket()
        .assistant("-o /tmp/never [[rate 0]] <speak>\0")
        .unwrap();
    probe.wait_idle();
    let heard = probe.sentences();
    assert_eq!(&heard[..3], ["First.", "Second?", "Third!"]);
    assert_eq!(heard.len(), 4);
    assert!(heard[3].starts_with("-o /tmp/never"));
    assert!(!heard[3].contains(['[', ']', '<', '>', '\0']));
}

#[test]
fn voice_speak_stop_cancels_current_and_queue_for_just_one_owner() {
    let _flags = crate::release::set_test_experiments(&[
        ReleaseFeature::VoiceSpeak,
        ReleaseFeature::Assistant,
    ]);
    let a = Owner::default();
    let b = Owner::default();
    let probe = probe();
    probe.hold(true);
    a.ticket().assistant("Active. Never.").unwrap();
    probe.wait_started(1);
    a.ticket().assistant("Queued").unwrap();
    b.ticket().assistant("Other").unwrap();
    a.stop();
    probe.wait_started(2);
    assert_eq!(probe.sentences(), ["Active.", "Other"]);
    assert_eq!(probe.cancelled(), 1);
    drop(b);
    probe.wait_idle();
    assert_eq!(probe.cancelled(), 2);
}

#[test]
fn voice_speak_failure_drops_the_rest_and_continues_with_next_job() {
    let _flags = crate::release::set_test_experiments(&[
        ReleaseFeature::VoiceSpeak,
        ReleaseFeature::Assistant,
    ]);
    let owner = Owner::default();
    let probe = probe();
    probe.fail_next();
    owner.ticket().assistant("Broken. Skipped.").unwrap();
    owner.ticket().assistant("Next.").unwrap();
    probe.wait_idle();
    assert_eq!(probe.sentences(), ["Broken.", "Next."]);
}

#[test]
fn voice_speak_bound_global_stop_and_shutdown() {
    let _flags = crate::release::set_test_experiments(&[
        ReleaseFeature::VoiceSpeak,
        ReleaseFeature::Assistant,
    ]);
    let owner = Owner::default();
    let pending = owner.ticket();
    let probe = probe();
    probe.hold(true);
    owner.ticket().assistant("Active").unwrap();
    probe.wait_started(1);
    for _ in 0..MAX_PENDING {
        owner.ticket().assistant("Queued").unwrap();
    }
    assert!(owner.ticket().assistant("Overflow").is_err());
    stop_all();
    assert!(pending.assistant("Stale").is_err());
    probe.wait_idle();
    owner.ticket().assistant("New").unwrap();
    probe.wait_started(2);
    owner.ticket().assistant("Unheard").unwrap();
    shutdown();
    probe.wait_idle();
    assert_eq!(probe.sentences(), ["Active", "New"]);
    assert_eq!(probe.cancelled(), 2);
    assert!(owner.ticket().assistant("After shutdown").is_err());
}
