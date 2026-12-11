//! Stint 2205: the queue carries only what needs the person. A child's
//! result and state go to its live parent agent; asks for authority and
//! anything an orphaned child reports still reach the person, named with
//! the tree they come from.
use super::*;
use plexi_protocol::AgentState;

fn set_pane(h: &mut HostHarness, pane_id: u64, name: &str, state: AgentState) {
    let term = h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .and_then(|p| p.as_terminal_mut())
        .expect("test terminal pane");
    term.name = Some(name.into());
    term.agent.as_mut().expect("agent pane").state = state;
}

/// A lead (`lead`) with one worker (`worker`); the lead's agent is in `lead_state`.
fn lead_and_worker(lead_state: AgentState) -> (HostHarness, u64, u64) {
    let mut h = HostHarness::new();
    let lead = add_test_terminal_pane(&mut h, Some(("claude", "lead")), None, None);
    let worker = add_test_terminal_pane(
        &mut h,
        Some(("claude", "worker")),
        Some(lead),
        Some(&format!("pane:{lead}")),
    );
    set_pane(&mut h, lead, "lead", lead_state);
    set_pane(&mut h, worker, "worker", AgentState::Working);
    (h, lead, worker)
}

fn record_result(h: &mut HostHarness, parent: Option<u64>, child: u64) {
    h.app.record_child_agent_result(
        parent,
        crate::workspace::QueuedChildResult {
            child_pane_id: child,
            child_agent: "worker".into(),
            status: "completed".into(),
            summary: Some("subtask finished".into()),
            result_json: "{}".into(),
            finished_at_epoch_secs: 1000,
        },
    );
    h.app.sync_attention_queue();
}

fn row<'a>(h: &'a HostHarness, id: &str) -> Option<&'a QueueBar> {
    h.app.attention_queue.items.iter().find(|b| b.id == id)
}

#[test]
fn a_child_result_and_state_with_a_live_parent_add_no_row() {
    let (mut h, lead, worker) = lead_and_worker(AgentState::Idle);
    record_result(&mut h, Some(lead), worker);
    set_pane(&mut h, worker, "worker", AgentState::Failed);
    h.app.sync_attention_queue();
    assert!(
        h.app.attention_queue.items.is_empty(),
        "the lead hears its worker; the person gets no row: {:?}",
        h.app.attention_queue.items
    );
}

#[test]
fn a_child_result_with_a_dead_parent_is_a_row_labelled_with_its_ancestry() {
    let (mut h, lead, worker) = lead_and_worker(AgentState::Failed);
    record_result(&mut h, Some(lead), worker);
    let bar = row(&h, &format!("child-result-{worker}")).expect("orphaned result reaches Ian");
    assert_eq!(bar.category, QueueCategory::Result);
    assert_eq!(bar.pane_name, "lead › worker");
}

#[test]
fn a_child_permission_ask_is_still_a_row_named_with_its_tree() {
    let (mut h, _lead, worker) = lead_and_worker(AgentState::Idle);
    set_pane(&mut h, worker, "worker", AgentState::NeedsYou);
    h.app.sync_attention_queue();
    let bar = row(&h, &format!("agent-ask-{worker}")).expect("authority still needs Ian");
    assert_eq!(bar.category, QueueCategory::Ask);
    assert_eq!(bar.pane_name, "lead › worker");
}

#[test]
fn a_top_level_agent_result_is_still_a_row() {
    let mut h = HostHarness::new();
    let agent = add_test_terminal_pane(&mut h, Some(("claude", "worker")), None, None);
    set_pane(&mut h, agent, "worker", AgentState::Working);
    record_result(&mut h, None, agent);
    let bar = row(&h, &format!("child-result-{agent}")).expect("Ian started it; Ian hears it");
    assert_eq!(bar.pane_name, "worker");
}
