//! Waits on an agent pane end truthfully (stint 1130).
use super::harness_tests::{read_json_response, temp_response};
use super::HostHarness;
use crate::host::pane::Pane;
use plexi_host_model::model::PaneId;
use plexi_protocol::{AgentState, HostRequest, PaneAgentState};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

fn scripted_terminal(h: &mut HostHarness, dir: &Path, body: &str) -> PaneId {
    let script = dir.join("fixture-shell.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _shell = crate::host::shell::set_test_shell_override(script.to_string_lossy());
    h.add_focused_terminal()
}

fn pump(h: &mut HostHarness, limit: Duration, mut done: impl FnMut(&mut HostHarness) -> bool) -> bool {
    let until = Instant::now() + crate::testing::load_aware_timeout(limit);
    while Instant::now() < until {
        h.run_frames(1);
        if done(h) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn answered(h: &mut HostHarness, path: &str) -> Value {
    assert!(
        pump(h, Duration::from_secs(25), |_| Path::new(path).exists()),
        "no reply at {path}"
    );
    read_json_response(path)
}

fn any_reply(path: &str) -> Option<String> {
    [path.to_string(), format!("{path}.err")]
        .into_iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
}

fn set_agent(h: &mut HostHarness, pane: PaneId, state: AgentState) {
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .set_agent(Some(PaneAgentState {
            pane_id: pane,
            state,
            agent: "codex".into(),
            detail: None,
            session_id: None,
        }));
}

fn harness_exit(h: &mut HostHarness, pane: PaneId, state: &str) {
    h.inject_ipc(
        serde_json::from_value(json!({
            "type":"set_agent_state","pane_id":pane,"state":state,"agent":"script",
            "event":"HarnessExit","detail":"harness exited without agent done",
        }))
        .unwrap(),
    );
    h.run_frames(2);
}

fn close(h: &mut HostHarness, pane: PaneId) {
    h.inject_ipc(HostRequest::ClosePane { pane_id: pane, response_file: None });
    h.run_frames(3);
    assert!(h.app.windows.iter().all(|window| !window.panes.contains_key(&pane)));
}

fn park_slot_wait(h: &mut HostHarness, dir: &Path, pane: PaneId) -> String {
    let reply = temp_response(dir, "slot-wait");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: pane,
        slot_name: "status".into(),
        pattern: "^done".into(),
        timeout_secs: 600.0,
        response_file: reply.clone(),
    });
    h.run_frames(1);
    assert!(any_reply(&reply).is_none());
    reply
}

#[test]
fn slot_wait_ends_when_its_pane_closes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let _keep = h.add_focused_terminal();
    let pane = h.add_focused_terminal();
    let reply = park_slot_wait(&mut h, tmp.path(), pane);
    close(&mut h, pane);
    h.run_frames(3);
    assert!(any_reply(&reply).is_some(), "still parked for 600 s after the pane closed");
}

#[test]
fn slot_wait_ends_when_its_terminal_exits() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = scripted_terminal(&mut h, tmp.path(), "printf 'up\\n'\nsleep 2\nexit 3");
    let reply = park_slot_wait(&mut h, tmp.path(), pane);
    let exited = pump(&mut h, Duration::from_secs(8), |h| {
        h.app.windows[0].panes.get(&pane).and_then(Pane::as_terminal).is_none_or(|t| t.exited)
    });
    assert!(exited);
    h.run_frames(3);
    assert!(any_reply(&reply).is_some(), "still parked for 600 s after the process exited");
}

fn park_result_wait(h: &mut HostHarness, dir: &Path, pane: PaneId) -> String {
    let reply = temp_response(dir, "result-wait");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id: pane, wait: true, timeout_secs: 600.0, response_file: reply.clone(),
    });
    h.run_frames(1);
    assert!(any_reply(&reply).is_none());
    reply
}

#[test]
fn result_wait_ends_when_the_harness_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let reply = park_result_wait(&mut h, tmp.path(), pane);
    harness_exit(&mut h, pane, "failed");
    assert!(any_reply(&reply).is_some(), "still parked for 600 s after a failed harness exit");
}

#[test]
fn result_wait_on_an_idle_agent_times_out_and_never_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    set_agent(&mut h, pane, AgentState::Idle);
    let reply = temp_response(tmp.path(), "idle");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id: pane, wait: true, timeout_secs: 0.1, response_file: reply.clone(),
    });
    let err = answered(&mut h, &format!("{reply}.err"));
    assert_eq!(err["timeout"], true, "{err}");
    assert!(!Path::new(&reply).exists());
}

#[test]
fn agent_wait_refuses_a_pane_that_never_existed() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let reply = temp_response(tmp.path(), "ghost");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![999_999], timeout_secs: 30.0, response_file: reply.clone(),
    });
    let reply = answered(&mut h, &reply);
    assert!(reply["ok"] != true, "{reply}");
}

fn child_result(child: PaneId) -> crate::workspace::QueuedChildResult {
    crate::workspace::QueuedChildResult {
        child_pane_id: child,
        child_agent: "codex".into(),
        status: "completed".into(),
        summary: Some("late".into()),
        result_json: "{}".into(),
        finished_at_epoch_secs: 1,
    }
}

fn queued(h: &HostHarness, parent: PaneId) -> usize {
    h.app.windows[0].panes[&parent].as_terminal().unwrap().pending_child_results.len()
}

/// A wait that timed out consumed nothing, so the late result still arrives.
#[test]
fn a_timed_out_agent_wait_does_not_lose_the_late_result() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let control = h.add_focused_terminal();
    let child = h.add_focused_terminal();
    set_agent(&mut h, parent, AgentState::Working);
    h.app.record_child_agent_result(Some(parent), child_result(control));
    assert_eq!(queued(&h, parent), 1, "control: an unwaited child is queued");
    let reply = temp_response(tmp.path(), "agent-wait");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![child], timeout_secs: 0.1, response_file: reply.clone(),
    });
    assert_eq!(answered(&mut h, &reply)["timeout"], true);
    h.app.record_child_agent_result(Some(parent), child_result(child));
    assert_eq!(queued(&h, parent), 2, "the late result never reached the parent");
}

/// A wait that arrives after the process ended is answered like a parked one.
#[test]
fn waits_that_arrive_after_the_process_exited_end_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = scripted_terminal(&mut h, tmp.path(), "exit 3");
    assert!(pump(&mut h, Duration::from_secs(5), |h| {
        h.app.windows[0].panes.get(&pane).and_then(Pane::as_terminal).is_some_and(|t| t.exited)
    }));
    let result = temp_response(tmp.path(), "result");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id: pane, wait: true, timeout_secs: 600.0, response_file: result.clone(),
    });
    let slot = temp_response(tmp.path(), "slot");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: pane, slot_name: "status".into(), pattern: "^done".into(),
        timeout_secs: 600.0, response_file: slot.clone(),
    });
    let agent = temp_response(tmp.path(), "agent");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![pane], timeout_secs: 600.0, response_file: agent.clone(),
    });
    h.run_frames(2);
    for path in [&result, &slot] {
        let reply = read_json_response(&format!("{path}.err"));
        assert_eq!(reply["error_code"], "pane_ended", "{reply}");
        assert!(reply["error"].as_str().unwrap().contains("exited (3)"), "{reply}");
        assert_eq!(reply["timeout"], false);
    }
    let reply = read_json_response(&agent);
    assert_eq!(reply["results"][0]["status"], "exited_unreported", "{reply}");
}

/// A relaunched agent is live again: the earlier failure does not end new waits.
#[test]
fn a_wait_on_a_relaunched_agent_stays_parked() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    harness_exit(&mut h, pane, "failed");
    set_agent(&mut h, pane, AgentState::Working);
    park_result_wait(&mut h, tmp.path(), pane);
    h.run_frames(3);
    assert_eq!(h.app.pending_result_waits.len(), 1);
}

/// One finished child of a wait that times out is still delivered later.
#[test]
fn a_timed_out_wait_on_two_children_keeps_the_finished_one_queued() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let (done, running) = (h.add_focused_terminal(), h.add_focused_terminal());
    set_agent(&mut h, parent, AgentState::Working);
    let reply = temp_response(tmp.path(), "two");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![done, running], timeout_secs: 0.5, response_file: reply.clone(),
    });
    h.run_frames(1);
    h.app.record_child_agent_result(Some(parent), child_result(done));
    assert_eq!(answered(&mut h, &reply)["timeout"], true);
    assert_eq!(queued(&h, parent), 1);
}

/// A wait that delivers a result consumes it: no second delivery by batch.
#[test]
fn a_delivered_result_is_not_queued_again() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let child = h.add_focused_terminal();
    set_agent(&mut h, parent, AgentState::Working);
    let reply = temp_response(tmp.path(), "one");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![child], timeout_secs: 30.0, response_file: reply.clone(),
    });
    h.run_frames(1);
    h.app.record_child_agent_result(Some(parent), child_result(child));
    assert_eq!(answered(&mut h, &reply)["ok"], true);
    assert_eq!(queued(&h, parent), 0);
}
