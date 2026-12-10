//! Stint 2126: the `agent_children` experiment places an agent spawned from a
//! pane in that pane's conjoined child context instead of a split beside it.
use crate::release::{set_test_experiments, ReleaseFeature, TestExperimentsGuard};
use crate::testing::HostHarness;
use plexi_protocol::HostRequest;
use serde_json::Value;

fn experiments(children: bool) -> TestExperimentsGuard {
    if children {
        set_test_experiments(&[ReleaseFeature::AgentMesh, ReleaseFeature::AgentChildren])
    } else {
        set_test_experiments(&[ReleaseFeature::AgentMesh])
    }
}

fn spawn_request(subcontext: Option<&str>, path: &str) -> HostRequest {
    HostRequest::AgentSpawn {
        anchor_pane: None,
        role: "implementer".into(),
        harness: "pi".into(),
        command: "sleep 30".into(),
        task: Some("build it".into()),
        subcontext: subcontext.map(str::to_string),
        ephemeral: Some(false),
        name: None,
        cwd: None,
        worktree: None,
        result_schema: None,
        initial_slots: vec![],
        focus: false,
        response_file: path.to_string(),
    }
}

/// `plexi agent spawn` from `parent`; returns `(pane_id, context_id)`.
fn spawn_from(h: &mut HostHarness, parent: u64, subcontext: Option<&str>) -> (u64, u64) {
    let path = crate::testing::reply::expect("agent-spawn");
    h.inject_from_pane(parent, spawn_request(subcontext, &path));
    h.hidden_frame();
    let reply: Value = serde_json::from_str(&crate::testing::reply::text(&path)).unwrap();
    let pane = reply["pane_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("{reply}"));
    (pane, reply["context_id"].as_u64().unwrap())
}

fn portal_count(h: &HostHarness) -> usize {
    h.app
        .windows
        .iter()
        .flat_map(|w| w.panes.values())
        .filter(|p| matches!(p, crate::host::pane::Pane::Portal(_)))
        .count()
}

fn window_of(h: &HostHarness, pane: u64) -> usize {
    h.app.find_pane_in_any_window(pane).expect("pane is live").0
}

#[test]
fn flag_on_two_spawns_from_one_parent_share_one_conjoined_child_context() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let parent_ctx = h.app.router.active().context_id;
    let parent_win = window_of(&h, parent);
    let parent_panes = h.app.windows[parent_win].panes.len();

    let (a, ctx_a) = spawn_from(&mut h, parent, None);
    let (b, ctx_b) = spawn_from(&mut h, parent, None);

    assert_ne!(ctx_a, parent_ctx, "the child lands in its own context");
    assert_eq!(ctx_a, ctx_b, "the second child joins the first's context");
    assert_eq!(h.app.conjoined_contexts.get(&ctx_a), Some(&parent));
    assert_eq!(
        h.app
            .router
            .iter()
            .find(|c| c.context_id == ctx_a)
            .and_then(|c| c.parent_id),
        Some(parent_ctx)
    );
    let child_win = window_of(&h, a);
    assert_eq!(child_win, window_of(&h, b));
    assert_eq!(h.app.windows[child_win].panes.len(), 2);
    assert_eq!(
        h.app.windows[parent_win].panes.len(),
        parent_panes,
        "the parent window gains no split"
    );
    assert_eq!(portal_count(&h), 0, "the parent window gains no portal");
    assert_eq!(
        h.app.active_focused_pane_id(),
        Some(parent),
        "the parent keeps focus"
    );
}

#[test]
fn flag_off_two_spawns_split_beside_the_parent_as_today() {
    let _x = experiments(false);
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let parent_ctx = h.app.router.active().context_id;
    let parent_win = window_of(&h, parent);
    let parent_panes = h.app.windows[parent_win].panes.len();

    let (a, ctx_a) = spawn_from(&mut h, parent, None);
    let (b, ctx_b) = spawn_from(&mut h, parent, None);

    assert_eq!((ctx_a, ctx_b), (parent_ctx, parent_ctx));
    assert_eq!(
        (window_of(&h, a), window_of(&h, b)),
        (parent_win, parent_win)
    );
    assert_eq!(h.app.windows[parent_win].panes.len(), parent_panes + 2);
    assert!(h.app.conjoined_contexts.is_empty());
    assert_eq!(h.app.router.len(), 1);
}

#[test]
fn flag_on_spawn_with_subcontext_keeps_its_portal() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let (_, ctx) = spawn_from(&mut h, parent, Some("named"));
    assert_eq!(h.app.context_name_for(ctx), "named");
    assert_eq!(portal_count(&h), 1, "--subcontext still links a portal");
    assert!(h.app.conjoined_contexts.is_empty());
}

#[test]
fn flag_on_parentless_spawn_lands_in_the_active_window() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let focused = h.add_focused_terminal();
    let ctx = h.app.router.active().context_id;
    let path = crate::testing::reply::expect("agent-spawn");
    let reply = h.app.agent_spawn_reply(
        &crate::broker::caller::RequestOrigin::outside_for_test(),
        &spawn_request(None, &path),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["context_id"].as_u64(), Some(ctx));
    assert_eq!(reply["parent_pane_id"], Value::Null);
    let pane = reply["pane_id"].as_u64().unwrap();
    assert_eq!(window_of(&h, pane), window_of(&h, focused));
    assert!(h.app.conjoined_contexts.is_empty());
}

#[test]
fn flag_on_closing_the_last_child_collapses_the_child_context() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let parent_ctx = h.app.router.active().context_id;
    let (a, ctx) = spawn_from(&mut h, parent, None);
    let (b, _) = spawn_from(&mut h, parent, None);
    assert!(h.app.dive_into_agent_children(parent));
    assert_eq!(h.app.router.active().context_id, ctx);
    h.hidden_frame();

    h.app.close_pane_by_id(a);
    h.hidden_frame();
    assert_eq!(h.app.router.active().context_id, ctx, "one child left");
    assert_eq!(h.app.conjoined_contexts.get(&ctx), Some(&parent));

    h.app.close_pane_by_id(b);
    h.hidden_frame();
    assert!(
        h.app.router.iter().all(|c| c.context_id != ctx),
        "child context removed"
    );
    assert!(h.app.conjoined_contexts.is_empty());
    assert_eq!(h.app.router.active().context_id, parent_ctx);
    assert_eq!(window_of(&h, parent), h.app.active_window);
    assert_eq!(h.app.active_focused_pane_id(), Some(parent));
}

/// Links are core layout state: a host restores them whatever the flag says,
/// and with the flag off only new spawns go back to splitting.
#[test]
fn a_workspace_saved_with_children_restores_with_the_flag_on_or_off() {
    for children_on_restore in [true, false] {
        let saved = experiments(true);
        // Kept alive: dropping the harness removes its profile directory.
        let mut h = HostHarness::new();
        let parent = h.add_focused_terminal();
        let (_, ctx) = spawn_from(&mut h, parent, None);
        spawn_from(&mut h, parent, None);
        assert!(h.app.save_workspace_now());
        drop(saved);
        let _x = experiments(children_on_restore);
        let mut restored = HostHarness::from_profile_dir(h.profile_dir().to_path_buf());
        restored.hidden_frame();
        let label = format!("flag on at restore: {children_on_restore}");
        assert_eq!(
            restored.app.conjoined_contexts.get(&ctx),
            Some(&parent),
            "{label}"
        );
        let child_win = restored
            .app
            .windows
            .iter()
            .position(|w| w.context_id == ctx)
            .expect("child context window restored");
        assert_eq!(restored.app.windows[child_win].panes.len(), 2, "{label}");
        assert_eq!(portal_count(&restored), 0, "{label}");
        assert!(restored.app.dive_into_agent_children(parent), "{label}");
    }
}

/// Stint 2146: a parent beside another pane, with two children in its
/// conjoined context. Returns `(parent, parent_ctx, child_ctx, [a, b])`.
fn parent_with_two_children(h: &mut HostHarness) -> (u64, u64, u64, [u64; 2]) {
    h.add_focused_terminal();
    let parent = h.add_focused_terminal();
    let parent_ctx = h.app.router.active().context_id;
    let (a, ctx) = spawn_from(h, parent, None);
    let (b, _) = spawn_from(h, parent, None);
    assert_eq!(h.app.conjoined_contexts.get(&ctx), Some(&parent));
    (parent, parent_ctx, ctx, [a, b])
}

/// The one portal in `context` that targets `target`.
fn portal_to(h: &HostHarness, context: u64, target: u64) -> u64 {
    let portals: Vec<u64> = h
        .app
        .windows
        .iter()
        .filter(|w| w.context_id == context)
        .flat_map(|w| w.panes.iter())
        .filter(|(_, p)| p.portal_target() == Some(target))
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(portals.len(), 1, "one portal to {target} in {context}");
    portals[0]
}

/// The children are alive and entering the portal shows both of them.
fn enter_portal_shows(h: &mut HostHarness, portal: u64, ctx: u64, children: [u64; 2]) {
    for child in children {
        assert!(
            h.app.find_pane_in_any_window(child).is_some(),
            "child {child} alive"
        );
    }
    let portal_win = window_of(h, portal);
    let idx = h
        .app
        .router
        .position(|c| c.context_id == h.app.windows[portal_win].context_id)
        .unwrap();
    h.app.switch_workspace(idx);
    assert!(h.app.pane_navigate(portal));
    assert!(h.app.toggle_columns_pane_zoom());
    assert_eq!(
        h.app.router.active().context_id,
        ctx,
        "entered the child context"
    );
    let shown = &h.app.windows[h.app.active_window].panes;
    assert!(
        children.iter().all(|c| shown.contains_key(c)),
        "both children shown"
    );
}

#[test]
fn closing_a_parent_rehomes_its_children_behind_a_portal() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let (parent, parent_ctx, ctx, children) = parent_with_two_children(&mut h);

    h.app.close_pane_by_id(parent);
    h.hidden_frame();

    assert!(h.app.conjoined_contexts.is_empty());
    let portal = portal_to(&h, parent_ctx, ctx);
    enter_portal_shows(&mut h, portal, ctx, children);
}

#[test]
fn pushing_a_parent_into_a_new_context_rehomes_its_children_behind_a_portal() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let (parent, parent_ctx, ctx, children) = parent_with_two_children(&mut h);

    h.app.push_pane_to_subcontext(None, Some(parent));
    h.hidden_frame();

    let pushed_ctx = h.app.windows[window_of(&h, parent)].context_id;
    assert_ne!(pushed_ctx, parent_ctx, "the parent moved");
    assert!(h.app.conjoined_contexts.is_empty());
    let portal = portal_to(&h, parent_ctx, ctx);
    enter_portal_shows(&mut h, portal, ctx, children);
}

#[test]
fn closing_the_last_child_deletes_the_child_context_and_logs_the_true_cause() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let (_, _, ctx, [a, b]) = parent_with_two_children(&mut h);
    let logs = crate::testing::test_log::capture();

    h.app.close_pane_by_id(a);
    h.hidden_frame();
    h.app.close_pane_by_id(b);
    h.hidden_frame();

    assert!(h.app.router.iter().all(|c| c.context_id != ctx));
    assert!(h.app.conjoined_contexts.is_empty());
    let unlinks: Vec<String> = logs
        .lines()
        .into_iter()
        .filter(|l| l.starts_with(&format!("conjoined: unlinked context={ctx} ")))
        .collect();
    assert_eq!(unlinks.len(), 1, "{unlinks:?}");
    assert!(
        unlinks[0].ends_with("the child context closed with its last child"),
        "{unlinks:?}"
    );
    assert_eq!(portal_count(&h), 0, "no portal for a closed context");
}

#[test]
fn a_rehomed_child_context_and_its_portal_survive_save_and_restore() {
    let _x = experiments(true);
    // Kept alive: dropping the harness removes its profile directory.
    let mut h = HostHarness::new();
    let (parent, parent_ctx, ctx, children) = parent_with_two_children(&mut h);
    h.app.close_pane_by_id(parent);
    h.hidden_frame();
    assert!(h.app.save_workspace_now());

    let mut restored = HostHarness::from_profile_dir(h.profile_dir().to_path_buf());
    restored.hidden_frame();
    assert!(restored.app.conjoined_contexts.is_empty());
    let portal = portal_to(&restored, parent_ctx, ctx);
    enter_portal_shows(&mut restored, portal, ctx, children);
}
