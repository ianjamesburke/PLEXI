use super::*;

/// Stint 1743: a pane lifetime is offered once or deny, never a
/// standing allow, whatever it asks for; a named agent keeps Always.
#[test]
fn a_pane_owner_is_offered_a_pane_lifetime_allow() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let root = crate::platform::path::canonical_or_self(&h.workspace_root());
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let pane_owner = crate::broker::principal::Principal::Pane(h.app.pane_principal(pane).unwrap());
    let agent = crate::broker::principal::Principal::agent("agent:options-fixture").unwrap();
    let mut asks = Vec::new();
    for (principal, tool, target) in [
        (
            &pane_owner,
            "agents.review",
            crate::broker::TargetType::HostTool,
        ),
        (
            &pane_owner,
            "pane.send",
            crate::broker::TargetType::HostTool,
        ),
        (&agent, "agents.review", crate::broker::TargetType::HostTool),
    ] {
        let call = format!("options-{tool}-{}", principal.actor_id());
        let crate::broker::gate::Admission::Required { pending_request_id } =
            monitor.admit(crate::broker::gate::AdmitRequest {
                call_id: &call,
                tool,
                input_json: &serde_json::json!({"marker": call}).to_string(),
                principal,
                actor_scope: crate::broker::ActorScope::Workspace,
                trust_origin: "host",
                workspace_root: &root,
                context_id: 0,
                package_id: "agents",
                instance_id: 0,
                target_type: target,
            })
        else {
            panic!("{tool} must ask");
        };
        asks.push(pending_request_id);
    }
    h.app.sync_attention_queue();
    let options = |id: &str| {
        &h.app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == id)
            .unwrap_or_else(|| panic!("no card for {id}"))
            .options
    };
    let keys = |id: &str| -> Vec<&str> { options(id).iter().map(|o| o.key.as_str()).collect() };
    assert_eq!(
        keys(&asks[0]),
        ["allow_once", "allow_session", "deny", "deny_always"]
    );
    assert_eq!(
        keys(&asks[1]),
        ["allow_once", "allow_session", "deny", "deny_always"]
    );
    assert_eq!(
        keys(&asks[2]),
        ["allow_once", "allow_always", "deny", "deny_always"]
    );
    let pane_send_label = &options(&asks[1])[1].label;
    assert!(
        pane_send_label.contains("any text to any pane"),
        "{pane_send_label}"
    );
    assert!(
        pane_send_label.contains("until this pane closes"),
        "{pane_send_label}"
    );
}

#[test]
fn pane_send_always_option_names_caller_breadth_and_expiry() {
    let options = pane_send_ask_options();
    assert_eq!(options[1].key, "allow_always");
    assert_eq!(
        options[1].label,
        "Allow this workspace caller any text to any pane for 30 days"
    );
}
use crate::broker::gate::{NeedsYouFile, NeedsYouKind, PermissionMonitor};
use crate::testing::HostHarness;

#[test]
fn closing_requester_pane_cancels_needs_you_approval() {
    use crate::broker::gate::{Admission, AdmitRequest, ContinuationState, NeedsYouResolution};
    use crate::broker::{ActorScope, TargetType};

    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let context = h.app.router.active().context_id;
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let principal = crate::broker::principal::Principal::Pane(h.app.pane_principal(pane).unwrap());
    let workspace = h.workspace_root();
    let id = match monitor.admit(AdmitRequest {
        call_id: "close-requester-test",
        tool: "pane.send",
        input_json: r#"{"pane_id":42,"operation_id":"close-requester-op"}"#,
        principal: &principal,
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root: &workspace,
        context_id: context,
        package_id: "",
        instance_id: 0,
        target_type: TargetType::Capability,
    }) {
        Admission::Required { pending_request_id } => pending_request_id,
        _ => panic!("expected approval"),
    };
    h.app.sync_attention_queue();
    let before = h.app.attention_queue.ask_count();
    assert!(before > 0);
    let grants = monitor.grant_store().records().len();
    h.app.close_pane_by_id(pane);
    h.app.sync_attention_queue();
    assert_eq!(
        monitor.host_records().question(&id).unwrap().resolution,
        Some(NeedsYouResolution::Retired)
    );
    assert_eq!(h.app.attention_queue.ask_count(), before - 1);
    assert!(!monitor
        .host_records()
        .questions(true)
        .iter()
        .any(|row| row.id == id));
    let list_path = crate::testing::reply::expect("needs-you-list");
    h.app.observe_needs_you(
        &crate::broker::caller::RequestOrigin::HostSystem,
        "list",
        None,
        None,
        &list_path,
    );
    let list: serde_json::Value = crate::testing::reply::json(&list_path);
    assert!(!list["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == id));
    let receipt = monitor
        .resolve_needs_you_from(&id, true, crate::broker::gate::ResolveSurface::Desktop)
        .unwrap();
    assert!(receipt.already);
    assert_eq!(receipt.resolution, NeedsYouResolution::Retired);
    assert!(monitor.approve_pending(&id, ApprovalChoice::Once).is_err());
    assert_eq!(monitor.grant_store().records().len(), grants);
    assert_eq!(
        monitor
            .host_records()
            .run("close-requester-op")
            .unwrap()
            .state,
        ContinuationState::Canceled
    );
    assert_eq!(
        monitor
            .host_records()
            .run(&id)
            .unwrap()
            .run_outcome
            .as_deref(),
        Some("ask_gone")
    );
}

#[test]
fn closing_context_cancels_all_requesters_and_context_approvals() {
    use crate::broker::gate::{Admission, AdmitRequest, NeedsYouResolution};
    use crate::broker::{ActorScope, TargetType};
    use crate::host::context::{Context, Window};

    let mut h = HostHarness::new();
    let survivor = h.add_focused_terminal();
    let first = h.add_focused_terminal();
    let second = h.add_focused_terminal();
    let root = h.app.router.active().context_id;
    h.app.set_context_columns(root, vec![vec![survivor]]);
    let context = h.app.next_window_id;
    h.app.next_window_id += 1;
    let window_id = h.app.next_window_id;
    h.app.next_window_id += 1;
    let root_path = h.app.router.active().root.clone();
    h.app.router.push(Context {
        name: "Disposable".into(),
        root: root_path.clone(),
        description: None,
        context_id: context,
        parent_id: None,
        depth: 0,
        parked: false,
    });
    let panes = [first, second]
        .into_iter()
        .map(|id| (id, h.app.windows[0].take_pane(id).unwrap()))
        .collect();
    h.app.windows.push(Window {
        name: String::new(),
        path: root_path,
        tree: egui_tiles::Tree::empty("disposable"),
        panes,
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 0,
        grid_y: 0,
        window_id,
        context_id: context,
        tree_history: Default::default(),
    });
    h.app
        .set_context_columns(context, vec![vec![first], vec![second]]);
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let workspace = h.workspace_root();
    let mut ids = Vec::new();
    for (i, (actor, ctx)) in [
        (first, root),
        (second, root),
        (survivor, context),
        (survivor, root),
    ]
    .into_iter()
    .enumerate()
    {
        let principal =
            crate::broker::principal::Principal::Pane(h.app.pane_principal(actor).unwrap());
        let call = format!("context-close-{i}");
        let args = format!(r#"{{"pane_id":42,"operation_id":"context-close-{i}"}}"#);
        let Admission::Required { pending_request_id } = monitor.admit(AdmitRequest {
            call_id: &call,
            tool: "pane.send",
            input_json: &args,
            principal: &principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: &workspace,
            context_id: ctx,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::Capability,
        }) else {
            panic!("expected approval")
        };
        ids.push(pending_request_id);
    }
    h.app.sync_attention_queue();
    let before = h.app.attention_queue.ask_count();
    let index = h.app.router.position(|c| c.context_id == context).unwrap();
    monitor.fail_audit(true);
    h.app.delete_context(index);
    monitor.fail_audit(false);
    h.app.sync_attention_queue();
    for id in &ids[..3] {
        assert_eq!(
            monitor.host_records().question(id).unwrap().resolution,
            Some(NeedsYouResolution::Retired)
        );
        assert!(monitor.approve_pending(id, ApprovalChoice::Once).is_err());
        assert_eq!(
            monitor.host_records().run(id).unwrap().state,
            crate::broker::gate::ContinuationState::Canceled
        );
    }
    assert!(monitor
        .host_records()
        .questions(true)
        .iter()
        .any(|row| row.id == ids[3]));
    assert_eq!(h.app.attention_queue.ask_count(), before - 3);
}

#[test]
fn unpacking_context_cancels_context_approval_but_preserves_pane() {
    use crate::broker::gate::{Admission, AdmitRequest, NeedsYouResolution};
    use crate::broker::{ActorScope, TargetType};
    use crate::host::context::{Context, Window};
    use crate::host::pane::{Pane, PortalPane};

    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let context = h.app.next_window_id;
    h.app.next_window_id += 1;
    let window_id = h.app.next_window_id;
    h.app.next_window_id += 1;
    let parent = h.app.router.active().context_id;
    let path = h.app.router.active().root.clone();
    h.app.router.push(Context {
        name: "Child".into(),
        root: path.clone(),
        description: None,
        context_id: context,
        parent_id: Some(parent),
        depth: 1,
        parked: false,
    });
    let child_pane = h.app.windows[0].take_pane(pane).unwrap();
    let mut tiles = egui_tiles::Tiles::default();
    let tile = tiles.insert_pane(pane);
    h.app.windows.push(Window {
        name: "Child".into(),
        path,
        tree: egui_tiles::Tree::new("child", tile, tiles),
        panes: [(pane, child_pane)].into_iter().collect(),
        focused_pane: Some(tile),
        zoomed_pane: None,
        grid_x: 0,
        grid_y: 0,
        window_id,
        context_id: context,
        tree_history: Default::default(),
    });
    let portal = pane + 1000000;
    h.app.windows[0]
        .panes
        .insert(
            portal,
            Pane::Portal(Box::new(PortalPane {
                pane_id: portal,
                target_context_id: context,
                context_state: None,
            })),
        )
        .unwrap();
    let mut tiles = egui_tiles::Tiles::default();
    let tile = tiles.insert_pane(portal);
    h.app.windows[0].tree = egui_tiles::Tree::new("parent", tile, tiles);
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let workspace = h.workspace_root();
    let principal = crate::broker::principal::Principal::Pane(h.app.pane_principal(pane).unwrap());
    let Admission::Required {
        pending_request_id: id,
    } = monitor.admit(AdmitRequest {
        call_id: "unpack-test",
        tool: "pane.send",
        input_json: r#"{"pane_id":42,"operation_id":"unpack-test"}"#,
        principal: &principal,
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root: &workspace,
        context_id: context,
        package_id: "",
        instance_id: 0,
        target_type: TargetType::Capability,
    })
    else {
        panic!("expected approval")
    };
    h.app.dissolve_portal(context);
    assert!(h.app.windows.iter().any(|w| w.panes.contains_key(&pane)));
    assert_eq!(
        monitor.host_records().question(&id).unwrap().resolution,
        Some(NeedsYouResolution::Retired)
    );
    assert!(monitor.approve_pending(&id, ApprovalChoice::Once).is_err());
}

#[test]
fn per_context_ask_count_matches_queue_labels_and_sidebar_badge() {
    let mut h = HostHarness::new();
    let ctx_alpha = h.app.router.active().context_id;
    h.app.rename_context(0, "ctx-alpha");
    let a1 = h.add_test_pane();
    let a2 = h.add_test_pane();
    let a3 = h.add_focused_terminal();
    if let Some(p) = h.app.windows[0]
        .panes
        .get_mut(&a1)
        .and_then(|p| p.as_terminal_mut())
    {
        p.name = Some("a1".to_string());
    }
    if let Some(p) = h.app.windows[0]
        .panes
        .get_mut(&a2)
        .and_then(|p| p.as_terminal_mut())
    {
        p.name = Some("a2".to_string());
    }
    if let Some(p) = h.app.windows[0]
        .panes
        .get_mut(&a3)
        .and_then(|p| p.as_terminal_mut())
    {
        p.name = Some("a3".to_string());
    }

    let pane_5 = h.add_focused_terminal();
    let ctx_beta = h.app.create_context_without_pty("ctx-beta", None);
    let beta_idx = h.app.router.active_idx();
    h.app.set_context_columns(ctx_beta, vec![vec![pane_5]]);

    h.app
        .set_context_columns(ctx_alpha, vec![vec![a1], vec![a2], vec![a3]]);
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    monitor
        .file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::Question,
            actor: crate::broker::principal::RecordOwner::Pane(h.app.pane_principal(a3).unwrap()),
            resource: format!("pane:{a3}"),
            summary: "claude-code is blocked".to_string(),
            expires_at: None,
            run_tag: Some(format!("pane:{a3}")),
        })
        .unwrap();
    monitor
        .file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::Question,
            actor: crate::broker::principal::RecordOwner::Pane(
                h.app.pane_principal(pane_5).unwrap(),
            ),
            resource: format!("pane:{pane_5}"),
            summary: "codex is blocked".to_string(),
            expires_at: None,
            run_tag: Some(format!("pane:{pane_5}")),
        })
        .unwrap();

    h.app
        .enqueue_ask("ask-a2", a2, "cargo test", 1_000, Vec::new());
    h.app
        .enqueue_ask("ask-pane5-2", pane_5, "git push", 2_000, Vec::new());

    for focus_idx in [beta_idx, 0] {
        h.app.switch_workspace(focus_idx);
        h.app.sync_attention_queue();

        for (cid, label) in [(ctx_alpha, "ctx-alpha"), (ctx_beta, "ctx-beta")] {
            let count = h.app.attention_queue.ask_count_for_context(cid);
            let label_count = h
                .app
                .attention_queue
                .items
                .iter()
                .filter(|b| b.category == QueueCategory::Ask && b.context_path == label)
                .count();
            assert_eq!(count, 2, "expected 2 asks in {label}");
            assert_eq!(
                count, label_count,
                "ask_count_for_context({label}) must equal ask bars labeled {label}"
            );
            assert_eq!(
                h.app.sidebar_context_badge_count(cid),
                count,
                "sidebar badge for {label} must use ask_count_for_context"
            );
        }
    }
}
