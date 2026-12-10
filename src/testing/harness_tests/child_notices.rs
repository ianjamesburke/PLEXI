//! Stint 2203: a parent hears when its child fails, stalls or exits
//! unreported, and `--submit` reaches a done child still at its prompt.
use super::*;
use plexi_protocol::{AgentState, HostRequest};

fn spawn_child(h: &mut HostHarness, parent: u64) -> u64 {
    let reply = crate::testing::reply::expect("child-notice-spawn");
    h.inject_from_pane(
        parent,
        HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "worker".into(),
            harness: "codex".into(),
            command: "sleep 30".into(),
            task: Some("Implement feature".into()),
            subcontext: None,
            ephemeral: Some(true),
            name: None,
            cwd: None,
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: reply.clone(),
        },
    );
    h.hidden_frame();
    let spawned = crate::testing::reply::json(&reply);
    spawned["pane_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("spawned child pane id: {spawned}"))
}

fn live_parent_with_child() -> (crate::release::TestExperimentsGuard, HostHarness, u64, u64) {
    let experiments = crate::release::set_test_experiments(&[
        crate::release::ReleaseFeature::AgentMesh,
        crate::release::ReleaseFeature::AgentChildren,
    ]);
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    set_agent(&mut h, parent, AgentState::Working);
    let child = spawn_child(&mut h, parent);
    (experiments, h, parent, child)
}

fn terminal(h: &mut HostHarness, pane: u64) -> &mut crate::host::pane::TerminalPane {
    h.app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane))
        .and_then(crate::host::pane::Pane::as_terminal_mut)
        .unwrap_or_else(|| panic!("terminal pane {pane}"))
}

fn set_agent(h: &mut HostHarness, pane: u64, state: AgentState) {
    let pane_ref = h
        .app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane))
        .unwrap_or_else(|| panic!("pane {pane}"));
    pane_ref.set_agent(Some(plexi_protocol::PaneAgentState {
        pane_id: pane,
        state,
        agent: "codex".into(),
        detail: None,
        session_id: None,
    }));
}

fn recv_wait(h: &mut HostHarness, parent: u64) -> String {
    let reply = crate::testing::reply::expect("child-notice-recv");
    h.inject_from_pane(
        parent,
        HostRequest::PaneMessageRecv {
            pane_id: parent,
            wait: true,
            timeout_secs: 30.0,
            response_file: reply.clone(),
        },
    );
    h.hidden_frame();
    reply
}

fn recv_now(h: &mut HostHarness, parent: u64) -> serde_json::Value {
    let reply = crate::testing::reply::expect("child-notice-recv-now");
    h.inject_from_pane(
        parent,
        HostRequest::PaneMessageRecv {
            pane_id: parent,
            wait: false,
            timeout_secs: 0.0,
            response_file: reply.clone(),
        },
    );
    h.hidden_frame();
    crate::testing::reply::json(&reply)
}

fn wait_on(h: &mut HostHarness, parent: u64, child: u64) -> String {
    let reply = crate::testing::reply::expect("child-notice-wait");
    h.inject_from_pane(
        parent,
        HostRequest::AgentWait {
            pane_ids: vec![child],
            timeout_secs: 30.0,
            response_file: reply.clone(),
        },
    );
    h.hidden_frame();
    reply
}

fn notices_from(messages: &serde_json::Value, child: u64) -> Vec<String> {
    messages
        .as_array()
        .unwrap_or_else(|| panic!("messages array: {messages}"))
        .iter()
        .filter(|m| m["from_pane_id"] == child)
        .filter_map(|m| m["payload"].as_str().map(str::to_string))
        .filter(|p| p.starts_with("[Plexi child state]"))
        .collect()
}

#[test]
fn a_child_killed_mid_turn_reaches_its_parents_inbox_within_a_second() {
    let (_experiments, mut h, parent, child) = live_parent_with_child();
    let bystander = h.add_test_pane();
    set_agent(&mut h, child, AgentState::Working);
    let recv = recv_wait(&mut h, parent);
    assert!(!crate::testing::reply::answered(&recv));

    let killed_at = std::time::Instant::now();
    h.app
        .pty_event_tx
        .send((
            child,
            egui_term::PtyEvent::Exit(egui_term::PtyExitStatus::Signal(9)),
        ))
        .unwrap();
    h.hidden_frame();
    assert!(
        crate::testing::reply::answered(&recv),
        "the parent's parked recv must wake on the kill"
    );
    assert!(killed_at.elapsed() < std::time::Duration::from_secs(1));
    let messages = crate::testing::reply::json(&recv);
    let notices = notices_from(&messages, child);
    assert_eq!(notices.len(), 1, "{messages}");
    assert!(notices[0].contains(&format!("#{child}")), "{messages}");
    assert!(notices[0].contains("failed"), "{messages}");
    assert!(
        h.app
            .pane_mailboxes
            .get(&bystander)
            .is_none_or(|q| q.is_empty()),
        "a notice goes to the child's parent only"
    );
}

#[test]
fn a_stalled_child_is_reported_once_and_answers_agent_wait() {
    let (_experiments, mut h, parent, child) = live_parent_with_child();
    set_agent(&mut h, child, AgentState::Idle);
    let wait = wait_on(&mut h, parent, child);
    assert!(!crate::testing::reply::answered(&wait));
    terminal(&mut h, child).fleet_since = crate::platform::clock::now_secs() - 10_000;
    h.run_frames(3);

    let waited = crate::testing::reply::json(&wait);
    assert_eq!(waited["ok"], true, "{waited}");
    assert_eq!(waited["status"], "child_state", "{waited}");
    assert_eq!(waited["children"][0]["pane_id"], child, "{waited}");
    assert_eq!(waited["children"][0]["state"], "stalled", "{waited}");

    let first = recv_now(&mut h, parent);
    let notices = notices_from(&first, child);
    assert_eq!(notices.len(), 1, "{first}");
    assert!(notices[0].contains("stalled"), "{first}");
    h.run_frames(5);
    assert!(notices_from(&recv_now(&mut h, parent), child).is_empty());
    let again = wait_on(&mut h, parent, child);
    assert!(
        !crate::testing::reply::answered(&again),
        "a delivered notice must not answer the next wait"
    );
}

#[test]
fn submit_reaches_a_done_child_at_its_prompt() {
    let (_experiments, mut h, parent, child) = live_parent_with_child();
    set_agent(&mut h, child, AgentState::Completed);
    let t = terminal(&mut h, child);
    t.agent_completed = true;
    // The harness is still the PTY's foreground program.
    t.activity = Some(AgentState::Working);

    let reply = crate::testing::reply::expect("child-notice-send");
    h.inject_from_pane(
        parent,
        HostRequest::PaneMessageSend {
            pane_id: child,
            payload: "one more thing".into(),
            submit: true,
            response_file: reply.clone(),
        },
    );
    h.hidden_frame();
    let sent = crate::testing::reply::json(&reply);
    assert_eq!(sent["woke"], true, "{sent}");
    assert_eq!(sent["status"], "delivered", "{sent}");
}

#[test]
fn submit_does_not_type_into_a_done_child_whose_harness_exited() {
    let (_experiments, mut h, parent, child) = live_parent_with_child();
    set_agent(&mut h, child, AgentState::Completed);
    let t = terminal(&mut h, child);
    t.agent_completed = true;
    t.activity = None;

    let reply = crate::testing::reply::expect("child-notice-send-shell");
    h.inject_from_pane(
        parent,
        HostRequest::PaneMessageSend {
            pane_id: child,
            payload: "one more thing".into(),
            submit: true,
            response_file: reply.clone(),
        },
    );
    h.hidden_frame();
    let sent = crate::testing::reply::json(&reply);
    assert_eq!(sent["woke"], false, "{sent}");
    assert_eq!(sent["status"], "queued", "{sent}");
}
