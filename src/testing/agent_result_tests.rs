//! An agent that exits without `agent done` has no result (stint 1130).
use super::harness_tests::{read_json_response, temp_response};
use super::HostHarness;
use plexi_host_model::model::PaneId;
use plexi_protocol::{AgentState, HostRequest, PaneAgentState};
use serde_json::json;
use std::path::Path;

fn set_agent(h: &mut HostHarness, pane: PaneId, state: AgentState) {
    let _ = h.app.windows[0].panes.get_mut(&pane).unwrap().set_agent(Some(PaneAgentState {
        pane_id: pane,
        state,
        agent: "codex".into(),
        detail: None,
        session_id: None,
    }));
}

fn unreported_exit(h: &mut HostHarness, pane: PaneId) {
    h.inject_ipc(
        serde_json::from_value(json!({
            "type":"set_agent_state","pane_id":pane,"state":"exited_unreported","agent":"script",
            "event":"HarnessExit","detail":"harness exited with code 0 without agent done",
        }))
        .unwrap(),
    );
    h.run_frames(2);
}

fn read_result(h: &mut HostHarness, dir: &Path, name: &str, pane: PaneId, wait: bool) -> String {
    let reply = temp_response(dir, name);
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id: pane,
        wait,
        timeout_secs: 600.0,
        response_file: reply.clone(),
    });
    h.run_frames(1);
    reply
}

#[test]
fn unvalidated_final_output_is_never_a_successful_result() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    set_agent(&mut h, pane, AgentState::Working);
    let parked = read_result(&mut h, tmp.path(), "parked", pane, true);
    unreported_exit(&mut h, pane);
    let late = read_result(&mut h, tmp.path(), "late", pane, false);
    let late_wait = read_result(&mut h, tmp.path(), "late-wait", pane, true);
    for path in [&parked, &late, &late_wait] {
        assert!(!Path::new(path).exists(), "delivered on the exit-0 channel");
        let reply = read_json_response(&format!("{path}.err"));
        assert_eq!(reply["error_code"], "exited_unreported", "{reply}");
        assert_eq!(reply["unvalidated_output"]["unvalidated"], true, "{reply}");
    }
}

/// The same report twice is one outcome, and never completion.
#[test]
fn a_repeated_unreported_exit_is_never_completed() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    set_agent(&mut h, pane, AgentState::Working);
    unreported_exit(&mut h, pane);
    unreported_exit(&mut h, pane);
    let state = h.app.windows[0].panes[&pane].agent().map(|a| a.state.clone());
    assert_eq!(state, Some(AgentState::ExitedUnreported));
}

#[test]
fn a_repeated_unreported_exit_reaches_the_parent_once() {
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let pane = h.add_focused_terminal();
    set_agent(&mut h, parent, AgentState::Working);
    set_agent(&mut h, pane, AgentState::Working);
    h.app.windows[0].panes.get_mut(&pane).unwrap().as_terminal_mut().unwrap().parent_pane_id =
        Some(parent);
    unreported_exit(&mut h, pane);
    let queue = |h: &mut HostHarness| {
        std::mem::take(
            &mut h.app.windows[0].panes.get_mut(&parent).unwrap().as_terminal_mut().unwrap()
                .pending_child_results,
        )
    };
    let delivered = queue(&mut h);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].status, "exited_unreported");
    unreported_exit(&mut h, pane);
    assert!(queue(&mut h).is_empty());
}

/// An agent working in the pane again can still commit a validated result.
#[test]
fn a_relaunched_agent_can_still_commit_its_result() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    unreported_exit(&mut h, pane);
    set_agent(&mut h, pane, AgentState::Working);
    let parked = read_result(&mut h, tmp.path(), "parked", pane, true);
    assert!(!Path::new(&format!("{parked}.err")).exists(), "a live agent may still report");
    let write = temp_response(tmp.path(), "write");
    h.inject_ipc(HostRequest::PaneResultWrite {
        pane_id: pane,
        payload: r#"{"verdict":"PASS"}"#.into(),
        response_file: write.clone(),
    });
    h.run_frames(1);
    assert_eq!(read_json_response(&write)["ok"], true);
    assert_eq!(read_json_response(&parked), json!({"verdict":"PASS"}));
    assert!(h.app.pane_results[&pane].unvalidated.is_none());
}

/// A caller blocked on the child is told it failed, with the output attached.
#[test]
fn a_blocked_agent_call_is_not_ok_after_an_unreported_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    set_agent(&mut h, pane, AgentState::Working);
    let reply = temp_response(tmp.path(), "call");
    h.app.park_agent_tool_wait(pane, &reply);
    unreported_exit(&mut h, pane);
    let reply = read_json_response(&reply);
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["status"], "exited_unreported");
    assert_eq!(reply["result"]["unvalidated"], true, "{reply}");
}
