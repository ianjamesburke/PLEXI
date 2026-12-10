use super::*;

fn spawn_child(h: &mut HostHarness, parent: u64) -> u64 {
    let reply = crate::testing::reply::expect("agent-ask-spawn");
    h.inject_from_pane(
        parent,
        plexi_protocol::HostRequest::AgentSpawn {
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

fn ask(h: &mut HostHarness, child: u64, question: &str) -> serde_json::Value {
    let reply = crate::testing::reply::expect("agent-ask");
    h.inject_ipc(plexi_protocol::HostRequest::AgentAsk {
        pane_id: child,
        question: question.into(),
        response_file: reply.clone(),
    });
    h.hidden_frame();
    crate::testing::reply::json(&reply)
}

fn wait_on(h: &mut HostHarness, parent: u64, child: u64) -> String {
    let reply = crate::testing::reply::expect("agent-ask-wait");
    h.inject_from_pane(
        parent,
        plexi_protocol::HostRequest::AgentWait {
            pane_ids: vec![child],
            timeout_secs: 30.0,
            response_file: reply.clone(),
        },
    );
    h.hidden_frame();
    reply
}

fn recv_wait(h: &mut HostHarness, parent: u64) -> String {
    let reply = crate::testing::reply::expect("agent-ask-recv");
    h.inject_from_pane(
        parent,
        plexi_protocol::HostRequest::PaneMessageRecv {
            pane_id: parent,
            wait: true,
            timeout_secs: 30.0,
            response_file: reply.clone(),
        },
    );
    h.hidden_frame();
    reply
}

fn live_parent_with_child() -> (crate::release::TestExperimentsGuard, HostHarness, u64, u64) {
    let experiments = crate::release::set_test_experiments(&[
        crate::release::ReleaseFeature::AgentMesh,
        crate::release::ReleaseFeature::AgentChildren,
    ]);
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    crate::testing::agent_submission_tests::set_agent(
        &mut h,
        parent,
        plexi_protocol::AgentState::Working,
    );
    let child = spawn_child(&mut h, parent);
    (experiments, h, parent, child)
}

/// Stint 2183: a child's `agent ask` reaches its live parent agent, which is
/// already parked on `pane message recv --wait` and `agent wait <child>`.
#[test]
fn a_childs_ask_wakes_its_parents_parked_recv_and_agent_wait() {
    let (_experiments, mut h, parent, child) = live_parent_with_child();
    let wait = wait_on(&mut h, parent, child);
    let recv = recv_wait(&mut h, parent);
    assert!(!crate::testing::reply::answered(&wait));
    assert!(!crate::testing::reply::answered(&recv));

    let asked = ask(&mut h, child, "BTreeMap or HashMap?");
    assert_eq!(asked["ok"], true, "{asked}");
    assert_eq!(asked["parent_pane_id"], parent, "{asked}");

    let waited = crate::testing::reply::json(&wait);
    assert_eq!(waited["ok"], true, "{waited}");
    assert_eq!(waited["status"], "question", "{waited}");
    assert_eq!(waited["questions"][0]["pane_id"], child, "{waited}");
    assert_eq!(
        waited["questions"][0]["question"], "BTreeMap or HashMap?",
        "{waited}"
    );

    let messages = crate::testing::reply::json(&recv);
    let message = &messages[0];
    assert_eq!(message["from_pane_id"], child, "{messages}");
    assert!(
        message["payload"]
            .as_str()
            .is_some_and(|text| text.contains("BTreeMap or HashMap?")),
        "{messages}"
    );
}

/// A wait started after the ask returns the open question once, then blocks
/// again until the child's next turn ends.
#[test]
fn an_agent_wait_after_the_ask_returns_the_open_question_once() {
    let (_experiments, mut h, parent, child) = live_parent_with_child();
    assert_eq!(ask(&mut h, child, "Ship it?")["ok"], true);

    let first = crate::testing::reply::json(&wait_on(&mut h, parent, child));
    assert_eq!(first["status"], "question", "{first}");
    assert_eq!(first["questions"][0]["question"], "Ship it?", "{first}");

    let again = wait_on(&mut h, parent, child);
    assert!(
        !crate::testing::reply::answered(&again),
        "a delivered question must not answer the next wait"
    );
}

/// A child's open question goes when its pane closes: no later wait can be
/// answered by a pane that is gone.
#[test]
fn closing_the_child_drops_its_open_question() {
    let (_experiments, mut h, _parent, child) = live_parent_with_child();
    assert_eq!(ask(&mut h, child, "Ship it?")["ok"], true);
    assert!(h.app.child_questions.contains_key(&child));
    h.inject_ipc(plexi_protocol::HostRequest::ClosePane {
        pane_id: child,
        response_file: None,
    });
    h.run_frames(3);
    assert!(!h.app.windows.iter().any(|w| w.panes.contains_key(&child)));
    assert!(!h.app.child_questions.contains_key(&child));
}
