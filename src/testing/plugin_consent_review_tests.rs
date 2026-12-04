//! Stint 2034, independent security review: one test per finding, each the
//! trigger the review named.

use crate::broker::gate::{
    Admission, AdmitRequest, ApprovalChoice, CardAdmission, CardWaiter, PermissionCaller,
    PermissionMutation, RevokeScope,
};
use crate::broker::principal::{Principal, RecordOwner};
use crate::broker::{ActorScope, TargetType};

use super::plugin_consent_tests::{manifest, with_sensitive_access, Rig, ID};

/// The fixture's card in `workspace`, waited on by `waiter`.
fn card_in(rig: &Rig, workspace: &std::path::Path, waiter: CardWaiter) -> String {
    let admitted = crate::host::plugin_consent::admit(
        &Rig::monitor(),
        &crate::host::plugin_consent::Subject {
            plugin_id: ID,
            plugin_dir: &rig.plugin_dir,
            workspace,
            load: None,
            pane: 0,
            waiter,
        },
        &crate::host::cli_ops::search_dirs(),
    )
    .unwrap();
    let CardAdmission::Waiting { pending_request_id } = admitted else {
        panic!("the card waits: {admitted:?}")
    };
    pending_request_id
}

fn held(name: &str) -> CardWaiter {
    CardWaiter::Held(name.to_string())
}

fn shown(card: &str) -> crate::broker::gate::PendingView {
    Rig::asks()
        .into_iter()
        .find(|ask| ask.pending_request_id == card)
        .expect("the card is open")
}

fn decide(card: &str, digest: &str, choice: ApprovalChoice) -> Result<(), String> {
    let evidence = crate::broker::consent::DecisionEvidence::for_test(card, &format!("{choice:?}"));
    Rig::monitor().decide_card(&evidence, card, digest, choice)
}

/// F1: an open whose set differs from the open card never merges into it:
/// the open card ends with no grant, its waiters wait on the new card, and
/// a decision naming the old card or its text is refused.
#[test]
fn f1_a_changed_set_replaces_the_card_and_its_waiters_move() {
    let rig = Rig::new();
    let first = card_in(&rig, &rig.workspace, held("one"));
    let first_digest = shown(&first).card_digest.unwrap();
    std::fs::write(rig.plugin_dir.join("manifest.toml"), manifest(true, true)).unwrap();
    let second = card_in(&rig, &rig.workspace, held("two"));
    assert_ne!(first, second, "a different set is a new card");
    assert_eq!(
        Rig::asks().len(),
        1,
        "the old card is gone: {:?}",
        Rig::asks()
    );
    assert_eq!(
        Rig::monitor().card_successor(&first),
        Some(crate::broker::gate::CardNext::Card(second.clone()))
    );
    assert!(decide(&first, &first_digest, ApprovalChoice::Forever).is_err());
    assert!(
        decide(&second, &first_digest, ApprovalChoice::Forever).is_err(),
        "the text shown was the old set"
    );
    assert!(
        Rig::rows().is_empty(),
        "nothing granted from what was not shown"
    );
    // Both waiters now wait on the new card: removing one keeps it.
    Rig::monitor().remove_card_waiter(&held("one"));
    assert_eq!(Rig::asks().len(), 1);
    let digest = shown(&second).card_digest.unwrap();
    decide(&second, &digest, ApprovalChoice::ThirtyDays).unwrap();
    assert_eq!(Rig::rows().len(), 5, "the five operations it showed");
}

/// R6: an open card is reconciled on every outcome. When a later inspection
/// finds everything already granted, the open card ends: a click on it
/// grants nothing, and its waiters re-check instead of waiting forever.
#[test]
fn r6_a_card_made_needless_by_a_later_inspection_ends() {
    let rig = Rig::new();
    let first = card_in(&rig, &rig.workspace, held("a"));
    Rig::monitor()
        .approve_pending(&first, ApprovalChoice::ThirtyDays)
        .unwrap();
    std::fs::write(rig.plugin_dir.join("manifest.toml"), manifest(true, true)).unwrap();
    let extra = card_in(&rig, &rig.workspace, held("b"));
    let digest = shown(&extra).card_digest.unwrap();
    std::fs::write(rig.plugin_dir.join("manifest.toml"), manifest(false, true)).unwrap();
    let admitted = crate::host::plugin_consent::admit(
        &Rig::monitor(),
        &crate::host::plugin_consent::Subject {
            plugin_id: ID,
            plugin_dir: &rig.plugin_dir,
            workspace: &rig.workspace,
            load: None,
            pane: 0,
            waiter: held("c"),
        },
        &crate::host::cli_ops::search_dirs(),
    )
    .unwrap();
    assert_eq!(admitted, CardAdmission::Granted);
    assert!(
        Rig::asks().is_empty(),
        "the needless card ended: {:?}",
        Rig::asks()
    );
    assert_eq!(
        Rig::monitor().card_successor(&extra),
        Some(crate::broker::gate::CardNext::Settled),
        "its waiters re-check"
    );
    assert!(decide(&extra, &digest, ApprovalChoice::Forever).is_err());
    assert!(
        !Rig::rows().iter().any(|row| row
            .resource_id
            .as_deref()
            .is_some_and(|id| id.starts_with("stint.extra#"))),
        "nothing granted for the removed line"
    );
}

/// R11: a card is never an ordinary ask. An ordinary load ask for the same
/// plugin gets its own id; the workspace inventory lists the card under its
/// workspace, not the profile folder its load line names; and a close
/// without the card's digest only cancels it, never denies.
#[test]
fn r11_a_card_is_never_an_ordinary_ask() {
    let rig = Rig::new();
    let CardAdmission::Waiting {
        pending_request_id: card,
    } = rig.card(true)
    else {
        panic!("the card waits")
    };
    let plugins = crate::platform::path::canonical_or_self(rig.plugin_dir.parent().unwrap());
    let principal = Principal::plugin(ID.to_string(), None);
    let ordinary = Rig::monitor().admit(AdmitRequest {
        call_id: "",
        tool: crate::host::plugin_admission::LOAD_INSTALLED_TOOL,
        input_json: "{}",
        principal: &principal,
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root: &plugins,
        context_id: 0,
        package_id: "",
        instance_id: 0,
        target_type: TargetType::Package,
    });
    match ordinary {
        Admission::Required { pending_request_id } => {
            assert_ne!(pending_request_id, card, "never the card's id")
        }
        _ => panic!("an ordinary load ask waits on its own"),
    }
    let records = Rig::monitor();
    let records = records.host_records();
    let workspace = crate::platform::path::canonical_or_self(&rig.workspace);
    assert!(records
        .pending_in_workspace(&workspace)
        .iter()
        .any(|row| row.pending_request_id == card));
    assert!(!records
        .pending_in_workspace(&plugins)
        .iter()
        .any(|row| row.pending_request_id == card));
    assert!(Rig::monitor()
        .resolve_needs_you_from(&card, true, crate::broker::gate::ResolveSurface::Desktop)
        .is_err());
    let closed = Rig::monitor()
        .resolve_needs_you_from(&card, false, crate::broker::gate::ResolveSurface::Socket)
        .unwrap();
    assert_eq!(
        closed.resolution,
        crate::broker::gate::NeedsYouResolution::Retired,
        "cancelled, not denied"
    );
    assert!(Rig::rows().is_empty());
}

/// R1: renewing a returning card for "until Plexi quits" replaces the
/// earlier 30-day rows, and that removal is sealed: after a restart the old
/// durable allows do not come back.
#[test]
fn r1_a_session_renewal_seals_the_durable_rows_it_replaced() {
    let rig = Rig::new();
    let first = card_in(&rig, &rig.workspace, held("a"));
    Rig::monitor()
        .approve_pending(&first, ApprovalChoice::ThirtyDays)
        .unwrap();
    std::fs::write(
        rig.plugin_dir.join("main.py"),
        format!("{}\n# edited\n", super::plugin_consent_tests::MAIN_PY),
    )
    .unwrap();
    let again = card_in(&rig, &rig.workspace, held("b"));
    Rig::monitor()
        .approve_pending(&again, ApprovalChoice::Session)
        .unwrap();
    assert!(Rig::rows()
        .iter()
        .all(|row| row.duration == crate::broker::GrantDuration::Session));
    crate::broker::gate::PermissionMonitor::reload_for_test(&crate::config::config_dir());
    let rows = Rig::rows();
    assert!(
        rows.is_empty(),
        "the replaced 30-day rows came back: {rows:?}"
    );
}

/// R12: when the audit fails after a card's rows are stored, the grant
/// stands with no dangling Needs-you item, and the batch's commit outcome is
/// owed under its grant id and written once the audit works again.
#[test]
fn r12_a_failed_post_save_audit_leaves_one_recoverable_outcome() {
    let rig = Rig::new();
    let card = card_in(&rig, &rig.workspace, held("w"));
    // The grant fact is written; every later append fails.
    Rig::monitor().fail_audit_after(Some(1));
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::ThirtyDays)
        .unwrap();
    let grant = Rig::rows()[0].grant_id.clone();
    assert!(
        !Rig::monitor()
            .host_records()
            .open()
            .iter()
            .any(|item| item.id == card),
        "no Needs-you item outlives the stored grant"
    );
    let commits = || {
        Rig::monitor()
            .host_records()
            .audit()
            .into_iter()
            .filter(|fact| fact.kind == "commit" && fact.grant_id == grant)
            .count()
    };
    assert_eq!(commits(), 0);
    Rig::monitor().fail_audit_after(None);
    Rig::monitor().prune_card_waiters();
    assert_eq!(commits(), 1, "the owed outcome is written once");
    Rig::monitor().prune_card_waiters();
    assert_eq!(commits(), 1);
}

/// F1: the same plugin in two workspaces is two cards, never one.
#[test]
fn f1_two_workspaces_never_share_a_card() {
    let rig = Rig::new();
    let other = rig.workspace.parent().unwrap().join("ws2");
    std::fs::create_dir_all(&other).unwrap();
    let a = card_in(&rig, &rig.workspace, held("a"));
    let b = card_in(&rig, &other, held("b"));
    assert_ne!(a, b);
    assert_eq!(Rig::asks().len(), 2);
    let again = card_in(&rig, &rig.workspace, held("a2"));
    assert_eq!(again, a, "an identical open joins its card");
}

/// F2: a permission-change request on a card is refused outright: no
/// generic prompt can stand in for the card.
#[test]
fn f2_a_permission_change_request_cannot_widen_a_card() {
    let rig = Rig::new();
    let card = card_in(&rig, &rig.workspace, held("w"));
    for owner in [
        RecordOwner::stored(crate::broker::ActorType::Agent, "agent:test"),
        RecordOwner::Host("human".into()),
    ] {
        let caller = PermissionCaller {
            owner,
            revoke_scope: RevokeScope::Own,
        };
        let outcome = Rig::monitor().mutate_entry_for(
            &card,
            "allow",
            &caller,
            Some(ApprovalChoice::ThirtyDays),
        );
        assert!(
            matches!(outcome, PermissionMutation::Rejected { .. }),
            "{outcome:?}"
        );
    }
    assert!(
        Rig::monitor()
            .host_records()
            .open()
            .iter()
            .all(|row| row.kind != crate::broker::gate::NeedsYouKind::PermissionChange),
        "no generic prompt filed"
    );
    assert!(Rig::rows().is_empty());
}

/// R16: a permission change is validated before it is filed. A 30-day
/// widening of an ordinary load ask, which the broker could never approve,
/// is refused at once and files no Needs-you prompt.
#[test]
fn r16_a_widen_the_broker_could_never_approve_is_refused_before_filing() {
    let rig = Rig::new();
    let plugins = crate::platform::path::canonical_or_self(rig.plugin_dir.parent().unwrap());
    let principal = Principal::plugin(ID.to_string(), None);
    let Admission::Required { pending_request_id } = Rig::monitor().admit(AdmitRequest {
        call_id: "",
        tool: crate::host::plugin_admission::LOAD_INSTALLED_TOOL,
        input_json: "{}",
        principal: &principal,
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root: &plugins,
        context_id: 0,
        package_id: "",
        instance_id: 0,
        target_type: TargetType::Package,
    }) else {
        panic!("an ordinary load ask")
    };
    let caller = PermissionCaller {
        owner: RecordOwner::Host("human".into()),
        revoke_scope: RevokeScope::Own,
    };
    let outcome = Rig::monitor().mutate_entry_for(
        &pending_request_id,
        "allow",
        &caller,
        Some(ApprovalChoice::ThirtyDays),
    );
    assert!(
        matches!(outcome, PermissionMutation::Rejected { .. }),
        "{outcome:?}"
    );
    assert!(
        Rig::monitor()
            .host_records()
            .open()
            .iter()
            .all(|row| row.kind != crate::broker::gate::NeedsYouKind::PermissionChange),
        "no prompt that could never be approved"
    );
}

/// F3: an ask whose tool is named like the card is an ordinary ask: no card
/// choices, and no Forever from the broker.
#[test]
fn f3_a_tool_named_like_the_card_is_not_a_card() {
    let _rig = Rig::new();
    let monitor = Rig::monitor();
    let principal = Principal::plugin_in_pane(ID, 5);
    let workspace = std::env::temp_dir();
    let admission = monitor.admit(AdmitRequest {
        call_id: "c1",
        tool: crate::broker::gate::PLUGIN_CONSENT_TOOL,
        input_json: "{}",
        principal: &principal,
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root: &workspace,
        context_id: 1,
        package_id: ID,
        instance_id: 5,
        target_type: TargetType::PluginConnector,
    });
    let Admission::Required { pending_request_id } = admission else {
        panic!("an ask")
    };
    assert_eq!(shown(&pending_request_id).card_digest, None);
    let refused = monitor.approve_pending(&pending_request_id, ApprovalChoice::Forever);
    assert!(refused.is_err(), "{refused:?}");
    assert!(Rig::rows().is_empty());
}

/// R10: a plugin connector named like the saved-secrets folder ask is not a
/// standing place: the broker refuses it a no-expiry grant, and the queue
/// does not present it as the folder question.
#[test]
fn r10_a_connector_named_like_the_folder_ask_is_not_a_standing_place() {
    let _rig = Rig::new();
    let monitor = Rig::monitor();
    let principal = Principal::plugin(ID.to_string(), None);
    let workspace = std::env::temp_dir();
    let admission = monitor.admit(AdmitRequest {
        call_id: "c1",
        tool: crate::broker::secret_folder::USE_FOLDER_TOOL,
        input_json: r#"{"id":"token"}"#,
        principal: &principal,
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root: &workspace,
        context_id: 0,
        package_id: ID,
        instance_id: 0,
        target_type: TargetType::PluginConnector,
    });
    let Admission::Required { pending_request_id } = admission else {
        panic!("an ask")
    };
    assert!(!shown(&pending_request_id).standing_place);
    let refused = monitor.approve_pending(&pending_request_id, ApprovalChoice::Forever);
    assert!(refused.is_err(), "{refused:?}");
    assert!(Rig::rows().is_empty());
}

/// F4: the CLI caller disconnects and the click lands before any sweep: the
/// decision grants nothing. Unknown liveness (no stream) is not live either.
#[test]
fn f4_a_click_after_the_caller_left_but_before_the_sweep_grants_nothing() {
    use std::os::unix::net::UnixStream;
    let rig = Rig::new();
    let token = format!("spawn-pane-response-{}", uuid::Uuid::new_v4());
    let (host, client) = UnixStream::pair().unwrap();
    assert!(crate::rpc::ReplyRegistry::register(&token, host));
    let card = card_in(&rig, &rig.workspace, CardWaiter::Reply(token.clone()));
    drop(client);
    let refused = Rig::monitor().approve_pending(&card, ApprovalChoice::Forever);
    assert!(refused.is_err(), "{refused:?}");
    assert!(Rig::rows().is_empty(), "no grant for a caller that left");
    Rig::monitor().prune_card_waiters();
    assert!(Rig::asks().is_empty(), "the sweep ends it");

    let unknown = card_in(
        &rig,
        &rig.workspace,
        CardWaiter::Reply("never-registered".into()),
    );
    assert!(Rig::monitor()
        .approve_pending(&unknown, ApprovalChoice::ThirtyDays)
        .is_err());
    assert!(Rig::rows().is_empty());
}

/// F4: a gone waiter ahead of a live one leaves the shared card open, and
/// the last waiter leaving ends it.
#[test]
fn f4_a_card_ends_only_with_its_last_waiter() {
    let rig = Rig::new();
    let card = card_in(&rig, &rig.workspace, CardWaiter::Reply("gone".into()));
    assert_eq!(card_in(&rig, &rig.workspace, held("palette")), card);
    Rig::monitor().prune_card_waiters();
    assert_eq!(Rig::asks().len(), 1, "a live waiter keeps it");
    let call = CardWaiter::Call {
        pane: 9,
        request: "r1".into(),
    };
    assert_eq!(card_in(&rig, &rig.workspace, call.clone()), card);
    Rig::monitor().remove_card_waiter(&held("palette"));
    assert_eq!(Rig::asks().len(), 1);
    Rig::monitor().remove_card_waiter(&call);
    assert!(Rig::asks().is_empty(), "the last waiter ended it");
    assert!(Rig::rows().is_empty());
}

/// F7: a package that cannot be read refuses the open; nothing is filed and
/// nothing starts.
#[test]
fn f7_an_unreadable_package_refuses_the_open() {
    use std::os::unix::fs::PermissionsExt;
    let mut rig = Rig::new();
    let secret = rig.plugin_dir.join("data.bin");
    std::fs::write(&secret, "x").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
    let starts = crate::host::plugin_admission::guest_starts_for_test();
    rig.open_from_palette();
    rig.h.run_frames(3);
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Rig::asks().is_empty(), "no card");
    assert!(rig.fixture_panes().is_empty());
    assert_eq!(
        crate::host::plugin_admission::guest_starts_for_test(),
        starts
    );
    let hint = rig.h.app.attention_queue.transient_hint.clone();
    assert!(
        hint.as_ref()
            .is_some_and(|(text, _)| text.contains("was not opened")),
        "{hint:?}"
    );
}

/// F7: a palette open resumes through the card again: a set that changed
/// after Allow raises a new card instead of starting.
#[test]
fn f7_palette_resume_reads_the_package_again() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let card = Rig::asks()[0].pending_request_id.clone();
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::ThirtyDays)
        .unwrap();
    std::fs::write(rig.plugin_dir.join("manifest.toml"), manifest(true, true)).unwrap();
    rig.h.run_frames(3);
    assert!(
        rig.fixture_panes().is_empty(),
        "nothing started on the old grant"
    );
    let asks = Rig::asks();
    assert_eq!(asks.len(), 1, "one new card: {asks:?}");
    assert!(
        asks[0].input_summary.contains("stint.extra"),
        "{}",
        asks[0].input_summary
    );
}

/// R5: a plugin the startup registry has not seen is gated as the launch
/// would find it: the gate rescans, the open waits on the plugin's card, and
/// nothing starts around it. An id that is still unknown is refused with
/// nothing filed.
#[test]
fn r5_a_registry_miss_is_gated_never_opened_around_the_card() {
    let mut rig = Rig::new();
    let away = rig.plugin_dir.with_extension("away");
    std::fs::rename(&rig.plugin_dir, &away).unwrap();
    let plugins = rig.plugin_dir.parent().unwrap().to_path_buf();
    rig.h.app.registries = crate::app::registry_views::RegistryViews::new_with_global(&plugins);
    std::fs::rename(&away, &rig.plugin_dir).unwrap();
    rig.open_from_cli();
    rig.h.run_frames(3);
    assert!(rig.fixture_panes().is_empty(), "nothing started");
    let asks = Rig::asks();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert!(
        asks[0].input_summary.contains("\nReads\n"),
        "the plugin's card, not a bare load ask: {}",
        asks[0].input_summary
    );
}

/// R5: the gate never answers Open for an id it cannot resolve to an
/// installed plugin: a registry miss is refused there, with nothing filed,
/// so no launch can find and start a package the gate never checked. A
/// builtin view still opens.
#[test]
fn r5_the_gate_refuses_a_registry_miss_and_files_nothing() {
    use crate::app::plugin_open::OpenGate;
    let mut rig = Rig::new();
    let window = rig.h.app.active_window;
    let gate = rig.h.app.plugin_open_gate(
        window,
        "no-such-plugin",
        Some(rig.workspace.clone()),
        None,
        crate::app::plugin_open::palette_waiter(),
    );
    assert!(matches!(gate, OpenGate::Refused(_)), "{gate:?}");
    assert!(Rig::asks().is_empty());
    let builtin = rig.h.app.plugin_open_gate(
        window,
        "assistant",
        Some(rig.workspace.clone()),
        None,
        crate::app::plugin_open::palette_waiter(),
    );
    assert!(matches!(builtin, OpenGate::Open), "{builtin:?}");
}

/// F8: every granted value is shown whole and escaped: the full host list,
/// argv arguments one by one, each operation's scopes, and paths that cannot
/// make a line of their own.
#[test]
fn f8_the_card_shows_every_value_whole_and_escaped() {
    let rig = Rig::new();
    // The manifest allows 32 hosts; long names push the list past any short cap.
    let hosts: Vec<String> = (0..32)
        .map(|n| format!("service-host-number-{n:02}.long-example-domain.com"))
        .collect();
    let quoted: Vec<String> = hosts.iter().map(|h| format!("\"{h}\"")).collect();
    let text = manifest(false, true)
        .replace(
            r#"capabilities = ["cli.operations", "timer"]"#,
            &format!(
                "capabilities = [\"cli.operations\", \"timer\", \"net.http\"]\nallowed_hosts = [{}]",
                quoted.join(", ")
            ),
        )
        .replace(r#"argv = ["echo", "list"]"#, r#"argv = ["echo", "two words"]"#)
        .replace(
            "[cli_operation.authority]\nmode = \"read\"\n\n[[cli_operation]]\nid = \"stint.show\"",
            "[cli_operation.authority]\nmode = \"read\"\nfs_read = [\"workspace/notes\"]\nnet_hosts = [\"api.example.com\"]\n\n[[cli_operation]]\nid = \"stint.show\"",
        );
    assert!(text.contains("fs_read"), "fixture edit applied");
    std::fs::write(rig.plugin_dir.join("manifest.toml"), text).unwrap();
    let workspace = rig
        .workspace
        .parent()
        .unwrap()
        .join("ws\nReads\nstint.fake  x");
    std::fs::create_dir_all(&workspace).unwrap();
    let card = card_in(&rig, &workspace, held("w"));
    let summary = shown(&card).input_summary;
    let all_hosts = hosts.join(", ");
    assert!(
        summary.contains(&all_hosts),
        "the whole host list: {summary}"
    );
    let list = summary
        .lines()
        .find(|line| line.starts_with("stint.list"))
        .unwrap();
    assert!(
        list.contains(r#"echo "two words""#),
        "quoted only where needed: {list}"
    );
    let scoped = summary
        .lines()
        .find(|line| line.starts_with("stint.list"))
        .unwrap();
    assert!(
        scoped.contains("reads workspace/notes") && scoped.contains("network api.example.com"),
        "{scoped}"
    );
    assert_eq!(
        summary.lines().filter(|line| *line == "Reads").count(),
        1,
        "a path makes no section: {summary}"
    );
    assert!(
        !summary.lines().any(|line| line.starts_with("stint.fake")),
        "{summary}"
    );
    assert!(!summary.contains("[truncated]"), "{summary}");
}

/// F12: a returning card's decision gives every line it shows the lifetime
/// chosen, and leaves no older row behind; the inventory lists the batch
/// once, capabilities counted.
#[test]
fn f12_a_returning_card_regrants_every_line_it_shows() {
    let rig = Rig::new();
    let text = with_sensitive_access(&manifest(false, true));
    std::fs::write(rig.plugin_dir.join("manifest.toml"), &text).unwrap();
    let card = card_in(&rig, &rig.workspace, held("w"));
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::ThirtyDays)
        .unwrap();
    assert_eq!(Rig::rows().len(), 4, "four operations");
    crate::host::cli_ops::fixture::install("b", &rig.bin);
    let again = card_in(&rig, &rig.workspace, held("w2"));
    Rig::monitor()
        .approve_pending(&again, ApprovalChoice::Forever)
        .unwrap();
    let rows = Rig::rows();
    assert_eq!(rows.len(), 4, "no older row left: {rows:?}");
    assert!(rows.iter().all(|row| row.expires_at.is_none()), "{rows:?}");
    assert!(rows.iter().all(|row| row.grant_id == rows[0].grant_id));
    let entries: Vec<_> = Rig::monitor()
        .host_records()
        .entries()
        .into_iter()
        .filter(|entry| entry.actor_id == ID)
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(
        entries[0].summary.contains("(4 permissions)"),
        "{}",
        entries[0].summary
    );
}

/// F13: a card's decision is one sealed fact naming every target, then its
/// commit. An audit that fails part way leaves no grant fact for a batch that
/// is not stored.
#[test]
fn f13_a_card_decision_is_one_sealed_fact_naming_every_target() {
    let rig = Rig::new();
    let text = with_sensitive_access(&manifest(false, true));
    std::fs::write(rig.plugin_dir.join("manifest.toml"), &text).unwrap();
    let card = card_in(&rig, &rig.workspace, held("w"));
    let grant_facts = || -> Vec<crate::broker::gate::AuditFact> {
        Rig::monitor()
            .host_records()
            .audit()
            .into_iter()
            .filter(|fact| fact.kind == "grant" && fact.actor.label() == ID)
            .collect()
    };
    // The second append fails.
    Rig::monitor().fail_audit_after(Some(1));
    let decided = Rig::monitor().approve_pending(&card, ApprovalChoice::ThirtyDays);
    Rig::monitor().fail_audit_after(None);
    let stored: Vec<String> = Rig::rows().into_iter().map(|row| row.grant_id).collect();
    assert!(
        grant_facts()
            .iter()
            .all(|fact| stored.contains(&fact.grant_id)),
        "a grant fact names a batch that is not stored ({decided:?}): {:?}",
        grant_facts()
    );
    if decided.is_err() {
        Rig::monitor()
            .approve_pending(&card, ApprovalChoice::ThirtyDays)
            .unwrap();
    }
    let grants = grant_facts();
    assert_eq!(grants[0].decision, "allow_until", "{grants:?}");
    assert_eq!(grants.len(), 1, "one grant fact per batch: {grants:?}");
    assert!(grants
        .iter()
        .all(|fact| fact.grant_id == grants[0].grant_id));
    let sealed =
        std::fs::read_to_string(crate::config::config_dir().join("permission-audit.jsonl"))
            .unwrap();
    let batch: Vec<serde_json::Value> = sealed
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        // Each sealed row carries its fact as a JSON string.
        .filter_map(|row| serde_json::from_str::<serde_json::Value>(row["fact"].as_str()?).ok())
        .find_map(|fact| fact.get("batch").and_then(|b| b.as_array()).cloned())
        .expect("the sealed fact names its batch");
    let targets: Vec<&str> = batch
        .iter()
        .map(|line| line["target_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        batch.len(),
        4,
        "the four operations, no capability: {targets:?}"
    );
    let resources: std::collections::BTreeSet<&str> = batch
        .iter()
        .map(|line| line["resource_id"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        resources.len(),
        4,
        "each line names its own target: {batch:?}"
    );
}

/// F14: a card that returns only because the allow expired says so and marks
/// each line as allowed before; the same plugin in a workspace it was never
/// allowed in reads as a first ask, with no marks.
#[test]
fn f14_an_expired_return_and_a_new_workspace_mark_honestly() {
    let rig = Rig::new();
    let text = with_sensitive_access(&manifest(false, true));
    std::fs::write(rig.plugin_dir.join("manifest.toml"), &text).unwrap();
    let card = card_in(&rig, &rig.workspace, held("w"));
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::ThirtyDays)
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    Rig::monitor().set_now_for_test(now + 31 * 24 * 3600);
    let again = shown(&card_in(&rig, &rig.workspace, held("w2"))).input_summary;
    assert!(
        again.contains("Asked again: the earlier allow ended."),
        "{again}"
    );
    for line in ["stint.version", "stint.list"] {
        let row = again.lines().find(|row| row.contains(line)).unwrap();
        assert!(
            row.starts_with("(allowed before, unchanged) "),
            "{line}: {again}"
        );
    }
    let elsewhere = rig.workspace.parent().unwrap().join("other");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let fresh = shown(&card_in(&rig, &elsewhere, held("w3"))).input_summary;
    assert!(!fresh.contains("Asked again"), "{fresh}");
    assert!(!fresh.contains("(allowed before"), "{fresh}");
}

/// `capability` used by the fixture from pane `owner` in `workspace`.
pub(crate) fn use_capability(
    workspace: &std::path::Path,
    owner: (u64, u64),
    capability: &str,
) -> Admission {
    let declared: Vec<String> = ["fs.read", "net.http"].map(String::from).to_vec();
    let hosts = vec!["api.example.com".to_string()];
    let workspace = crate::platform::path::canonical_or_self(workspace);
    let message = match capability {
        "fs.read" => serde_json::json!({"type": "fs_read", "path": "notes.txt"}),
        _ => serde_json::json!({"type": "http_request", "url": "https://api.example.com/x"}),
    };
    crate::host::wasm_python::consent::admit_request(
        &Rig::monitor(),
        &crate::host::wasm_python::consent::Request {
            plugin_id: ID,
            owner: Some(owner),
            workspace_root: &workspace,
            declared: &declared,
            allowed_hosts: &hosts,
            capability,
            message: &message,
            call_id: "pycap_f11",
            waiting: 0,
        },
        owner.0,
        owner.1,
    )
}

/// F5/F11: "Allow until Plexi quits" covers this plugin in this workspace from
/// any of its panes, never another workspace, and is gone after a restart:
/// the next open raises the card again and nothing was ever saved.
#[test]
fn f5_f11_until_plexi_quits_covers_the_workspace_and_ends_with_the_host() {
    let rig = Rig::new();
    let card = card_in(&rig, &rig.workspace, held("w"));
    assert!(
        shown(&card)
            .input_summary
            .contains("covers this plugin in this workspace until Plexi quits"),
        "{}",
        shown(&card).input_summary
    );
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::Session)
        .unwrap();
    let grant = Rig::rows()[0].grant_id.clone();
    for pane in [77, 88] {
        let admitted = crate::host::plugin_consent::admit(
            &Rig::monitor(),
            &crate::host::plugin_consent::Subject {
                plugin_id: ID,
                plugin_dir: &rig.plugin_dir,
                workspace: &rig.workspace,
                load: None,
                pane,
                waiter: held("pane"),
            },
            &crate::host::cli_ops::search_dirs(),
        )
        .unwrap();
        assert_eq!(admitted, CardAdmission::Granted, "pane {pane} asked again");
    }
    assert!(Rig::asks().is_empty(), "no second ask");
    let elsewhere = rig.workspace.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    card_in(&rig, &elsewhere, held("x"));
    let saved = std::fs::read_to_string(crate::config::config_dir().join("grants.toml"))
        .unwrap_or_default();
    assert!(!saved.contains(&grant), "never saved: {saved}");
    crate::broker::gate::PermissionMonitor::reload_for_test(&crate::config::config_dir());
    assert!(Rig::rows().is_empty(), "gone after a restart");
    assert!(
        matches!(rig.card(false), CardAdmission::Waiting { .. }),
        "the next open asks again"
    );
}

/// F8: a value too long to show in full is never granted: the card says
/// which, and offers only Deny; the broker refuses any allow on it.
#[test]
fn f8_a_value_too_long_to_show_makes_the_card_deny_only() {
    let rig = Rig::new();
    let long = "x".repeat(2000);
    let text = manifest(false, true).replace(
        r#"argv = ["echo", "list"]"#,
        &format!(r#"argv = ["echo", "{long}"]"#),
    );
    assert!(text.contains(&long), "fixture edit applied");
    std::fs::write(rig.plugin_dir.join("manifest.toml"), text).unwrap();
    let card = card_in(&rig, &rig.workspace, held("w"));
    let view = shown(&card);
    assert!(
        view.input_summary
            .contains("stint.list is too long to show in full, so this card offers only Deny."),
        "{}",
        view.input_summary
    );
    assert!(
        !view.input_summary.contains(&long),
        "the long value is not shown"
    );
    for choice in [
        ApprovalChoice::Session,
        ApprovalChoice::ThirtyDays,
        ApprovalChoice::Forever,
    ] {
        assert!(
            Rig::monitor().approve_pending(&card, choice).is_err(),
            "{choice:?} granted an unshown value"
        );
    }
    assert!(Rig::rows().is_empty());
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::Deny)
        .unwrap();
}

/// R7: Deny-only follows from the rendered form. An argument just under the
/// limit raw but over it once quoted is never hidden behind a marker and
/// granted; slot types and permitted values are on the card.
#[test]
fn r7_deny_only_is_derived_from_the_rendered_argument() {
    let rig = Rig::new();
    let quoted_over = format!("{} {}", "y".repeat(300), "z".repeat(210));
    assert!(quoted_over.chars().count() <= 512, "raw fits the limit");
    let text = manifest(false, true).replace(
        r#"argv = ["echo", "list"]"#,
        &format!(r#"argv = ["echo", "{quoted_over}"]"#),
    );
    std::fs::write(rig.plugin_dir.join("manifest.toml"), text).unwrap();
    let card = card_in(&rig, &rig.workspace, held("w"));
    let summary = shown(&card).input_summary;
    assert!(
        summary.contains("stint.list is too long to show in full, so this card offers only Deny."),
        "{summary}"
    );
    assert!(Rig::monitor()
        .approve_pending(&card, ApprovalChoice::Session)
        .is_err());
    assert!(Rig::rows().is_empty());
}

/// R7: an operation's slots are shown with their type and permitted values.
#[test]
fn r7_slot_types_and_values_are_on_the_card() {
    let rig = Rig::new();
    let card = card_in(&rig, &rig.workspace, held("w"));
    let summary = shown(&card).input_summary;
    let show = summary
        .lines()
        .find(|line| line.starts_with("stint.show"))
        .unwrap();
    assert!(show.contains("; {id} is "), "{show}");
}

/// R14: whitespace inside a quoted argument survives as escapes, so no
/// wrapping can merge "a  b" into "a b"; a card past the total disclosure
/// budget offers only Deny.
#[test]
fn r14_quoted_whitespace_is_kept_and_a_total_budget_gates_allow() {
    let rig = Rig::new();
    let text = manifest(false, true).replace(
        r#"argv = ["echo", "list"]"#,
        "argv = [\"echo\", \"a  b\\tc\"]",
    );
    std::fs::write(rig.plugin_dir.join("manifest.toml"), text).unwrap();
    let card = card_in(&rig, &rig.workspace, held("w"));
    let list = shown(&card)
        .input_summary
        .lines()
        .find(|line| line.starts_with("stint.list"))
        .unwrap()
        .to_string();
    assert!(list.contains(r#""a\u{20}\u{20}b\tc""#), "{list}");
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::Deny)
        .unwrap();

    // One operation with 32 arguments near the value limit: every value fits
    // alone, the card as a whole does not.
    let rig = Rig::new();
    let arg = "q".repeat(510);
    let mut text = manifest(false, true);
    let argv: Vec<String> = (0..31).map(|_| format!("\"{arg}\"")).collect();
    text = text.replace(
        r#"argv = ["echo", "list"]"#,
        &format!("argv = [\"echo\", {}]", argv.join(", ")),
    );
    std::fs::write(rig.plugin_dir.join("manifest.toml"), text).unwrap();
    let card = card_in(&rig, &rig.workspace, held("w2"));
    let summary = shown(&card).input_summary;
    assert!(
        summary.contains("this card is too long to show in full"),
        "{summary}"
    );
    assert!(Rig::monitor()
        .approve_pending(&card, ApprovalChoice::Session)
        .is_err());
}

/// R15: a workspace path that is not UTF-8 refuses the card before hashing;
/// nothing panics and nothing is filed.
#[test]
fn r15_a_non_utf8_workspace_refuses_without_panicking() {
    use std::os::unix::ffi::OsStrExt;
    let rig = Rig::new();
    let workspace = rig
        .workspace
        .parent()
        .unwrap()
        // The file system refuses to create it; the path alone must not panic.
        .join(std::ffi::OsStr::from_bytes(b"ws-\xff"));
    let refused = crate::host::plugin_consent::admit(
        &Rig::monitor(),
        &crate::host::plugin_consent::Subject {
            plugin_id: ID,
            plugin_dir: &rig.plugin_dir,
            workspace: &workspace,
            load: None,
            pane: 0,
            waiter: held("w"),
        },
        &crate::host::cli_ops::search_dirs(),
    );
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.contains("not valid UTF-8")),
        "{refused:?}"
    );
    assert!(Rig::asks().is_empty());
}

/// Queue an outside-pane `view open` of the fixture naming `label`, as
/// `plexi view open` from a terminal outside Plexi does, and wake the host.
fn queue_open(rig: &mut Rig, label: &str) {
    let dir = crate::config::config_dir().join("spawn-queue");
    std::fs::create_dir_all(&dir).unwrap();
    let request = serde_json::json!({
        "type_id": ID,
        "cwd": rig.workspace.to_string_lossy(),
        "response_file": label,
        "origin": "pane new",
    });
    std::fs::write(
        dir.join(format!("{}-{}.json", uuid::Uuid::new_v4(), label.len())),
        request.to_string(),
    )
    .unwrap();
    rig.h.inject_ipc(plexi_protocol::HostRequest::Wake);
    rig.h.run_frames(3);
}

/// The owner's case: `plexi view open` from a terminal outside any Plexi
/// pane goes through the spawn queue with a receipt the host holds. Parked
/// on the card it is told so, waits past its deadline, and gets the pane.
#[test]
fn an_outside_pane_view_open_waits_past_its_deadline_for_allow() {
    use std::os::unix::net::UnixStream;
    let mut rig = Rig::new();
    let label = format!("queued-spawn-response-{}", uuid::Uuid::new_v4());
    let (host, mut client) = UnixStream::pair().unwrap();
    // As the host's spawn_receipt handler binds it.
    assert!(crate::rpc::ReplyRegistry::register(&label, host));
    crate::rpc::ReplyRegistry::hold_spawn_receipt(&label);
    let deadline = std::time::Duration::from_millis(300);
    let queue_file = crate::config::config_dir().join("spawn-queue/none.json");
    let waiter = std::thread::spawn(move || {
        crate::cli::queued_spawn::wait(&queue_file, &mut client, deadline)
    });
    queue_open(&mut rig, &label);
    assert_eq!(Rig::asks().len(), 1, "one card");
    let parked_until = std::time::Instant::now() + deadline * 3;
    while std::time::Instant::now() < parked_until {
        rig.h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        !waiter.is_finished(),
        "the outside caller gave up on the card"
    );
    let card = Rig::asks()[0].pending_request_id.clone();
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::Session)
        .unwrap();
    rig.until("the reply", |_| waiter.is_finished());
    let outcome = waiter.join().unwrap();
    let crate::cli::queued_spawn::SpawnOutcome::Answered(reply) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(reply.contains("pane_id"), "{reply}");
}

/// R8: a queued `view open` waits on its receipt stream, and that stream is
/// its liveness: when the outside caller gives up, the card ends and a
/// click grants nothing.
#[test]
fn r8_a_queued_caller_that_gives_up_ends_the_card() {
    use std::os::unix::net::UnixStream;
    let mut rig = Rig::new();
    let label = format!("queued-spawn-response-{}", uuid::Uuid::new_v4());
    let (host, client) = UnixStream::pair().unwrap();
    assert!(crate::rpc::ReplyRegistry::register(&label, host));
    crate::rpc::ReplyRegistry::hold_spawn_receipt(&label);
    queue_open(&mut rig, &label);
    let card = Rig::asks()[0].pending_request_id.clone();
    drop(client);
    rig.h.run_frames(3);
    assert!(
        Rig::monitor()
            .approve_pending(&card, ApprovalChoice::Session)
            .is_err(),
        "the card outlived its only caller"
    );
    assert!(Rig::rows().is_empty());
    assert!(rig.fixture_panes().is_empty());
}

/// F10: the host signals only a receipt it holds, and each once. A queued
/// request naming a label the host never bound, or one already used, gets no
/// reply stream; no other reader is written to.
#[test]
fn f10_a_queued_label_the_host_does_not_hold_is_never_signalled() {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    let mut rig = Rig::new();
    let label = format!("queued-spawn-response-{}", uuid::Uuid::new_v4());
    let (host, mut victim) = UnixStream::pair().unwrap();
    // A live stream the host did not bind as a spawn receipt.
    assert!(crate::rpc::ReplyRegistry::register(&label, host));
    queue_open(&mut rig, &label);
    assert_eq!(Rig::asks().len(), 1, "the open still waits on its card");
    victim.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 64];
    assert!(
        victim.read(&mut buf).is_err(),
        "nothing written to an unbound stream"
    );

    // A held receipt answers one queued request only.
    crate::rpc::ReplyRegistry::hold_spawn_receipt(&label);
    queue_open(&mut rig, &label);
    queue_open(&mut rig, &label);
    assert!(
        !crate::rpc::ReplyRegistry::take_spawn_receipt(&label),
        "used once"
    );
    let read = victim.read(&mut buf).unwrap_or(0);
    assert_eq!(
        &buf[..read],
        crate::rpc::AWAITING_PERSON,
        "told exactly once"
    );
    crate::rpc::ReplyRegistry::remove(&label);
}
