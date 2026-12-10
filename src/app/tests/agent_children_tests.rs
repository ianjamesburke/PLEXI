//! Stint 2126 and 2199: with the `agent_children` experiment on, an agent
//! spawned from a pane is a background tab of that pane's own tile, in the
//! pane's own context; with it off it splits beside the pane as before.
use crate::release::{set_test_experiments, ReleaseFeature, TestExperimentsGuard};
use crate::testing::HostHarness;
use plexi_protocol::{AgentState, HostRequest, PaneAgentState};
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

/// The tab group holding `pane`'s tile: its members in tab order.
fn tab_members(h: &HostHarness, pane: u64) -> Vec<u64> {
    let win = &h.app.windows[window_of(h, pane)];
    let tile = win.tree.tiles.find_pane(&pane).expect("pane has a tile");
    win.compute_tab_info()
        .get(&tile)
        .map(|group| group.members.clone())
        .unwrap_or_default()
}

/// The state a tab nub is painted from: the pane's shown state.
fn nub(h: &HostHarness, pane: u64) -> Option<AgentState> {
    h.app
        .windows
        .iter()
        .find_map(|w| w.panes.get(&pane))
        .and_then(|p| p.effective_activity().cloned())
}

fn report(h: &mut HostHarness, pane: u64, state: AgentState) {
    h.app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane))
        .unwrap()
        .set_agent(Some(PaneAgentState {
            pane_id: pane,
            state,
            agent: "pi".into(),
            detail: None,
            session_id: None,
        }));
}

fn header_pips(h: &HostHarness, pane: u64) -> Vec<(u64, AgentState)> {
    h.app
        .windows
        .iter()
        .find_map(|w| w.panes.get(&pane))
        .and_then(|p| p.as_terminal())
        .map(|t| {
            t.child_pips
                .iter()
                .map(|pip| (pip.pane_id, pip.state.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// A parent beside another pane, with three children spawned from it.
fn parent_with_three_children(h: &mut HostHarness) -> (u64, [u64; 3]) {
    h.add_focused_terminal();
    let parent = h.add_focused_terminal();
    let children = [(); 3].map(|_| spawn_from(h, parent, None).0);
    h.hidden_frame();
    (parent, children)
}

#[test]
fn flag_on_three_spawns_are_three_background_tabs_of_the_parent_tile_with_nubs() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let ctx = h.app.router.active().context_id;
    let (parent, children) = parent_with_three_children(&mut h);

    assert_eq!(h.app.router.len(), 1, "no child context");
    assert_eq!(portal_count(&h), 0, "no portal");
    assert_eq!(
        tab_members(&h, parent),
        vec![parent, children[0], children[1], children[2]],
        "the children are tabs of the parent's tile, in spawn order"
    );
    for child in children {
        assert_eq!(h.app.windows[window_of(&h, child)].context_id, ctx);
        assert_eq!(
            nub(&h, child),
            Some(AgentState::Working),
            "child {child} has a nub"
        );
    }
    assert_eq!(
        h.app.active_focused_pane_id(),
        Some(parent),
        "the parent keeps focus and stays the active tab"
    );
    assert_eq!(
        header_pips(&h, parent)
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        children.to_vec(),
        "one header pip per direct child"
    );
}

#[test]
fn a_grandchild_needing_you_colours_its_parents_nub_and_the_top_parents_pip() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let (top, [lead, other, _]) = parent_with_three_children(&mut h);
    let (grandchild, _) = spawn_from(&mut h, lead, None);
    report(&mut h, grandchild, AgentState::NeedsYou);
    h.hidden_frame();

    assert_eq!(
        nub(&h, lead),
        Some(AgentState::NeedsYou),
        "the lead's tab nub"
    );
    assert_eq!(nub(&h, other), Some(AgentState::Working));
    let pips = header_pips(&h, top);
    assert_eq!(
        pips.iter()
            .find(|(id, _)| *id == lead)
            .map(|(_, s)| s.clone()),
        Some(AgentState::NeedsYou),
        "the top parent's pip for the lead: {pips:?}"
    );
    assert_eq!(
        header_pips(&h, lead),
        vec![(grandchild, AgentState::NeedsYou)]
    );
    assert!(
        !pips.iter().any(|(id, _)| *id == grandchild),
        "a pip is per direct child only"
    );
}

#[test]
fn closing_the_parent_leaves_its_children_as_ordinary_panes() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let ctx = h.app.router.active().context_id;
    let (parent, children) = parent_with_three_children(&mut h);

    h.app.close_pane_by_id(parent);
    h.hidden_frame();

    assert!(h.app.find_pane_in_any_window(parent).is_none());
    for child in children {
        let win = window_of(&h, child);
        assert_eq!(
            h.app.windows[win].context_id, ctx,
            "child {child} stays in place"
        );
    }
    assert_eq!(tab_members(&h, children[0]), children.to_vec());
    assert_eq!(h.app.router.len(), 1);
    assert_eq!(portal_count(&h), 0, "nothing to re-home");
}

#[test]
fn a_workspace_saved_with_child_tabs_restores_them_as_tabs() {
    let _x = experiments(true);
    // Kept alive: dropping the harness removes its profile directory.
    let mut h = HostHarness::new();
    let (parent, children) = parent_with_three_children(&mut h);
    assert!(h.app.save_workspace_now());
    let mut restored = HostHarness::from_profile_dir(h.profile_dir().to_path_buf());
    restored.hidden_frame();
    assert_eq!(
        tab_members(&restored, parent),
        [vec![parent], children.to_vec()].concat()
    );
    assert_eq!(restored.app.router.len(), 1);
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
}
