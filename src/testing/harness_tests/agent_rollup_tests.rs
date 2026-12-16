//! Stint 2198: a parent pane's shown status rolls up its live children's.
use super::*;
use crate::release::{set_test_experiments, ReleaseFeature, TestExperimentsGuard};
use plexi_protocol::{AgentState, HostRequest, PaneAgentState};

fn experiments(children: bool) -> TestExperimentsGuard {
    if children {
        set_test_experiments(&[ReleaseFeature::AgentMesh, ReleaseFeature::AgentChildren])
    } else {
        set_test_experiments(&[ReleaseFeature::AgentMesh])
    }
}

fn report(h: &mut HostHarness, pane: PaneId, state: AgentState) {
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

/// An agent pane reporting `state`, a child of `parent` when given.
fn agent(h: &mut HostHarness, parent: Option<PaneId>, state: AgentState) -> PaneId {
    let pane = h.add_focused_terminal();
    report(h, pane, state);
    terminal_mut(h, pane).parent_pane_id = parent;
    pane
}

fn terminal_mut(h: &mut HostHarness, pane: PaneId) -> &mut crate::host::pane::TerminalPane {
    h.app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane))
        .and_then(|p| p.as_terminal_mut())
        .unwrap()
}

fn shown(h: &mut HostHarness, pane: PaneId) -> Option<AgentState> {
    h.hidden_frame();
    h.app
        .windows
        .iter()
        .find_map(|w| w.panes.get(&pane))
        .and_then(|p| p.effective_activity().cloned())
}

#[test]
fn idle_parent_with_working_child_shows_working() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let parent = agent(&mut h, None, AgentState::Idle);
    agent(&mut h, Some(parent), AgentState::Working);
    assert_eq!(shown(&mut h, parent), Some(AgentState::Working));
}

#[test]
fn a_child_needing_you_beats_a_working_child() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let parent = agent(&mut h, None, AgentState::Idle);
    agent(&mut h, Some(parent), AgentState::Working);
    agent(&mut h, Some(parent), AgentState::NeedsYou);
    assert_eq!(shown(&mut h, parent), Some(AgentState::NeedsYou));
}

#[test]
fn done_or_exited_children_leave_the_parents_own_state() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let parent = agent(&mut h, None, AgentState::Idle);
    agent(&mut h, Some(parent), AgentState::Completed);
    let exited = agent(&mut h, Some(parent), AgentState::Working);
    assert_eq!(shown(&mut h, parent), Some(AgentState::Working));
    terminal_mut(&mut h, exited).exited = true;
    assert_eq!(shown(&mut h, parent), Some(AgentState::Idle));
}

#[test]
fn a_grandchild_rolls_up_two_levels() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let root = agent(&mut h, None, AgentState::Idle);
    let lead = agent(&mut h, Some(root), AgentState::Idle);
    agent(&mut h, Some(lead), AgentState::NeedsYou);
    assert_eq!(shown(&mut h, lead), Some(AgentState::NeedsYou));
    assert_eq!(shown(&mut h, root), Some(AgentState::NeedsYou));
}

#[test]
fn the_parents_own_attention_state_is_not_hidden_by_working_children() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let parent = agent(&mut h, None, AgentState::Blocked);
    agent(&mut h, Some(parent), AgentState::Working);
    assert_eq!(shown(&mut h, parent), Some(AgentState::Blocked));
}

#[test]
fn flag_off_the_parent_shows_only_its_own_state() {
    let _x = experiments(false);
    let mut h = HostHarness::new();
    let parent = agent(&mut h, None, AgentState::Idle);
    agent(&mut h, Some(parent), AgentState::Working);
    assert_eq!(shown(&mut h, parent), Some(AgentState::Idle));
    let states = agent_states(&mut h);
    assert!(
        states.iter().all(|s| s.get("rollup").is_none()),
        "{states:?}"
    );
}

fn agent_states(h: &mut HostHarness) -> Vec<serde_json::Value> {
    let path = crate::testing::reply::expect("agent-states");
    h.inject_ipc(HostRequest::GetAgentStates {
        response_file: path.clone(),
    });
    h.hidden_frame();
    serde_json::from_str(&crate::testing::reply::text(&path)).unwrap()
}

/// `agent status` and `pane state` read the same roll-up; the parent's own
/// reported state stays as reported.
#[test]
fn agent_states_and_pane_state_carry_the_rollup() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    let parent = agent(&mut h, None, AgentState::Idle);
    for _ in 0..3 {
        agent(&mut h, Some(parent), AgentState::Working);
    }
    let states = agent_states(&mut h);
    let row = states
        .iter()
        .find(|s| s["pane_id"] == parent)
        .unwrap_or_else(|| panic!("{states:?}"));
    assert_eq!(row["state"], "idle", "{row}");
    assert_eq!(
        row["rollup"],
        serde_json::json!({"state": "working", "children": 3}),
        "{row}"
    );

    let path = crate::testing::reply::expect("pane-state");
    h.inject_ipc(HostRequest::GetPaneState {
        pane_id: parent,
        response_file: path.clone(),
        stale_after_secs: None,
        capture_lines: None,
    });
    h.hidden_frame();
    let state: serde_json::Value =
        serde_json::from_str(&crate::testing::reply::text(&path)).unwrap();
    assert_eq!(state["agent_activity"]["state"], "idle", "{state}");
    assert_eq!(
        state["rollup"],
        serde_json::json!({"state": "working", "children": 3}),
        "{state}"
    );
}

fn read_tree(h: &mut HostHarness) -> serde_json::Value {
    let path = crate::testing::reply::expect("get-agent-tree");
    let cmd = serde_json::from_value(serde_json::json!({
        "type":"get_agent_tree", "response_file":path
    }))
    .expect("agent tree wire request");
    h.inject_ipc(cmd);
    h.hidden_frame();
    serde_json::from_str(&crate::testing::reply::text(&path)).unwrap()
}

#[test]
fn agent_tree_refuses_when_the_experiment_is_off() {
    let _x = experiments(true);
    let mut h = HostHarness::new();
    agent(&mut h, None, AgentState::Working);
    let reply = read_tree(&mut h);
    assert_eq!(reply["ok"], false);
    assert!(reply.get("rows").is_none());
}

#[test]
fn agent_tree_separates_own_state_attention_and_descendant_activity() {
    let _x = set_test_experiments(&[ReleaseFeature::FollowWork]);
    let mut h = HostHarness::new();
    let root = agent(&mut h, None, AgentState::Idle);
    let lead = agent(&mut h, Some(root), AgentState::Working);
    let worker = agent(&mut h, Some(lead), AgentState::NeedsYou);
    h.hidden_frame();
    let tree = read_tree(&mut h);
    let rows = tree["rows"].as_array().unwrap();
    let row = |id| rows.iter().find(|r| r["pane_id"] == id).unwrap();
    assert_eq!(row(root)["state"], "idle");
    assert_eq!(row(root)["rollup"]["state"], "needs_you");
    assert!(row(root)["attention"].is_null());
    assert_eq!(row(worker)["parent_pane_id"], lead);
    assert_eq!(row(lead)["parent_pane_id"], root);
    assert_eq!(row(worker)["attention"], "pane");
    assert_eq!(
        h.app.agent_tree_snapshot(u64::MAX)["rows"],
        serde_json::json!([])
    );
}

#[test]
fn agent_tree_keeps_the_closed_report_in_its_original_context() {
    let _x = set_test_experiments(&[ReleaseFeature::FollowWork]);
    let mut h = HostHarness::new();
    let lead = agent(&mut h, None, AgentState::Working);
    let worker = agent(&mut h, Some(lead), AgentState::Working);
    terminal_mut(&mut h, worker).work_ref = Some("pr-6".into());
    let reply = crate::testing::reply::expect("tree-done");
    h.inject_ipc(HostRequest::AgentDone {
        pane_id: worker,
        summary: Some("Review ready".into()),
        result: Some(r#"{"artifact":"review.md","work_ref":"spoof","other":"HIDDEN"}"#.into()),
        response_file: reply.clone(),
    });
    h.run_frames(1);
    assert_eq!(crate::testing::reply::json(&reply)["ok"], true);
    h.app.close_pane_by_id(worker);
    let tree = read_tree(&mut h);
    let rows = tree["rows"].as_array().unwrap();
    let row = rows.iter().find(|r| r["pane_id"] == worker).unwrap();
    assert_eq!(row["live"], false);
    assert_eq!(row["work_ref"], "pr-6");
    assert_eq!(row["summary"], "Review ready");
    assert_eq!(row["artifact"], "review.md");
    assert_eq!(row["parent_pane_id"], lead);
    assert!(!tree.to_string().contains("HIDDEN"));
    assert_eq!(
        h.app.agent_tree_snapshot(u64::MAX)["rows"],
        serde_json::json!([])
    );
}

#[test]
fn agent_tree_uses_only_the_current_turn_and_projects_public_result_fields() {
    let _x = set_test_experiments(&[ReleaseFeature::FollowWork]);
    let mut h = HostHarness::new();
    let worker = agent(&mut h, None, AgentState::Completed);
    let result = h.app.pane_results.entry(worker).or_default();
    result
        .write_payload(
            r#"{"work_ref":"pr-5","owner":"day","artifact":"notes.md","private":"UNRELATED"}"#,
        )
        .unwrap();
    let tree = read_tree(&mut h);
    assert!(!tree.to_string().contains("UNRELATED"));
    assert_eq!(tree["rows"][0]["work_ref"], "pr-5");
    assert_eq!(tree["rows"][0]["artifact"], "notes.md");
    assert_eq!(tree["rows"][0]["turn"], 1);
    assert!(h.app.pane_results.get_mut(&worker).unwrap().begin_turn());
    let next = read_tree(&mut h);
    assert_eq!(next["rows"][0]["turn"], 2);
    assert!(next["rows"][0]["artifact"].is_null());
    assert!(next["rows"][0]["owner"].is_null());
}
