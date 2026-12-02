//! Waits on an agent pane end truthfully (stint 1130).

use super::HostHarness;
use crate::host::pane::Pane;
use plexi_host_model::model::PaneId;
use plexi_protocol::{AgentState, HostRequest, PaneAgentState};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) fn scripted_terminal(h: &mut HostHarness, dir: &Path, body: &str) -> PaneId {
    let script = dir.join("fixture-shell.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _shell = crate::host::shell::set_test_shell_override(script.to_string_lossy());
    h.add_focused_terminal()
}

pub(super) fn pump(h: &mut HostHarness, limit: Duration, mut done: impl FnMut(&mut HostHarness) -> bool) -> bool {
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
        pump(h, Duration::from_secs(25), |_| crate::testing::reply::answered(path)),
        "no reply at {path}"
    );
    crate::testing::reply::json(path)
}

fn any_reply(path: &str) -> Option<String> {
    [path.to_string(), format!("{path}.err")]
        .into_iter()
        .find_map(|p| crate::testing::reply::read_to_string(&p).ok())
}

pub(super) fn set_agent(h: &mut HostHarness, pane: PaneId, state: AgentState) {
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

pub(super) fn harness_exit(h: &mut HostHarness, pane: PaneId, state: &str) {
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
    let reply = crate::testing::reply::expect("slot-wait");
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
    let reply = crate::testing::reply::json(&format!("{reply}.err"));
    assert_eq!(reply["error_code"], "pane_ended", "{reply}");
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
    let reply = crate::testing::reply::json(&format!("{reply}.err"));
    assert!(reply["error"].as_str().unwrap().contains("exited (3)"), "{reply}");
}

fn park_result_wait(h: &mut HostHarness, dir: &Path, pane: PaneId) -> String {
    let reply = crate::testing::reply::expect("result-wait");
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
    let reply = crate::testing::reply::json(&format!("{reply}.err"));
    assert_eq!(reply["error_code"], "pane_ended", "{reply}");
    assert_eq!(reply["timeout"], false);
    assert!(
        reply["error"].as_str().unwrap().starts_with(&format!(
            "the agent in pane {pane} ended: harness exited without agent done"
        )),
        "{reply}"
    );
}

#[test]
fn result_wait_on_an_idle_agent_times_out_and_never_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    set_agent(&mut h, pane, AgentState::Idle);
    let reply = crate::testing::reply::expect("idle");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id: pane, wait: true, timeout_secs: 0.1, response_file: reply.clone(),
    });
    let err = answered(&mut h, &format!("{reply}.err"));
    assert_eq!(err["timeout"], true, "{err}");
    assert!(!crate::testing::reply::answered(&reply));
}

#[test]
fn agent_wait_refuses_a_pane_that_never_existed() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let reply = crate::testing::reply::expect("ghost");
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
    let reply = crate::testing::reply::expect("agent-wait");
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
    let result = crate::testing::reply::expect("result");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id: pane, wait: true, timeout_secs: 600.0, response_file: result.clone(),
    });
    let slot = crate::testing::reply::expect("slot");
    h.inject_ipc(HostRequest::SlotWait {
        pane_id: pane, slot_name: "status".into(), pattern: "^done".into(),
        timeout_secs: 600.0, response_file: slot.clone(),
    });
    let agent = crate::testing::reply::expect("agent");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![pane], timeout_secs: 600.0, response_file: agent.clone(),
    });
    h.run_frames(2);
    for path in [&result, &slot] {
        let reply = crate::testing::reply::json(&format!("{path}.err"));
        assert_eq!(reply["error_code"], "pane_ended", "{reply}");
        assert!(reply["error"].as_str().unwrap().contains("exited (3)"), "{reply}");
        assert_eq!(reply["timeout"], false);
    }
    let reply = crate::testing::reply::json(&agent);
    assert_eq!(reply["results"][0]["status"], "exited_unreported", "{reply}");
}

pub(super) fn hook(h: &mut HostHarness, pane: PaneId, state: &str, event: &str) {
    h.inject_ipc(
        serde_json::from_value(json!({
            "type":"set_agent_state","pane_id":pane,"state":state,"agent":"codex","event":event,
        }))
        .unwrap(),
    );
    h.run_frames(1);
}

/// A relaunched agent is live again: the earlier lifetime's failure ends no
/// new wait, and neither does a turn of its own that fails.
#[test]
fn waits_on_a_relaunched_agent_stay_parked_through_a_failed_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = h.add_focused_terminal();
    harness_exit(&mut h, pane, "failed");
    hook(&mut h, pane, "working", "UserPromptSubmit");
    park_result_wait(&mut h, tmp.path(), pane);
    park_slot_wait(&mut h, tmp.path(), pane);
    let agent = crate::testing::reply::expect("agent");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![pane], timeout_secs: 600.0, response_file: agent.clone(),
    });
    h.run_frames(2);
    assert!(any_reply(&agent).is_none(), "answered with the earlier lifetime's failure");
    hook(&mut h, pane, "failed", "StopFailure");
    h.run_frames(3);
    assert_eq!(
        (
            h.app.pending_result_waits.len(),
            h.app.pending_slot_waits.len(),
            h.app.pending_agent_waits.len()
        ),
        (1, 1, 1),
        "a failed turn is not the end of a live agent"
    );
}

/// A harness with no hooks is seen in the pane's foreground instead.
#[test]
fn a_relaunch_without_hooks_is_observed_from_its_process() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let fake = tmp.path().join("codex");
    std::fs::copy("/bin/sleep", &fake).unwrap();
    let pane = h.add_focused_terminal();
    harness_exit(&mut h, pane, "failed");
    assert!(h.app.pane_end_reason(pane).is_some());
    h.terminal_backend(pane).process_command(egui_term::BackendCommand::Write(
        format!("{} 30\n", fake.display()).into_bytes(),
    ));
    assert!(
        pump(&mut h, Duration::from_secs(15), |h| h.app.pane_end_reason(pane).is_none()),
        "the running agent never cleared the earlier failure"
    );
}

/// A wait that times out delivers nothing, and its rerun delivers each result
/// once.
#[test]
fn a_timed_out_wait_hands_over_nothing_and_its_rerun_delivers_once() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let (done, running) = (h.add_focused_terminal(), h.add_focused_terminal());
    set_agent(&mut h, parent, AgentState::Working);
    let wait = |h: &HostHarness, name: &str, secs: f64| {
        let reply = crate::testing::reply::expect(name);
        h.inject_ipc(HostRequest::AgentWait {
            pane_ids: vec![done, running], timeout_secs: secs, response_file: reply.clone(),
        });
        reply
    };
    let first = wait(&h, "two", 0.5);
    h.run_frames(1);
    h.app.record_child_agent_result(Some(parent), child_result(done));
    let reply = answered(&mut h, &first);
    assert_eq!(reply["timeout"], true);
    assert!(reply["results"].is_null(), "{reply}");
    assert_eq!(reply["pending"], json!([running]));
    assert_eq!(queued(&h, parent), 1, "kept for the parent");
    let second = wait(&h, "again", 30.0);
    h.run_frames(1);
    h.app.record_child_agent_result(Some(parent), child_result(running));
    let reply = answered(&mut h, &second);
    assert_eq!(reply["results"].as_array().unwrap().len(), 2, "{reply}");
    assert_eq!(queued(&h, parent), 0, "nothing left to deliver a second time");
}

/// A wait that delivers a result consumes it: no second delivery by batch.
#[test]
fn a_delivered_result_is_not_queued_again() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let child = h.add_focused_terminal();
    set_agent(&mut h, parent, AgentState::Working);
    let reply = crate::testing::reply::expect("one");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![child], timeout_secs: 30.0, response_file: reply.clone(),
    });
    h.run_frames(1);
    h.app.record_child_agent_result(Some(parent), child_result(child));
    assert_eq!(answered(&mut h, &reply)["ok"], true);
    assert_eq!(queued(&h, parent), 0);
}

/// A wait whose caller died holds nothing back, finished or not.
#[test]
fn a_killed_waiter_does_not_take_the_result_with_it() {
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let (child, running) = (h.add_focused_terminal(), h.add_focused_terminal());
    set_agent(&mut h, parent, AgentState::Idle);
    let token = crate::testing::reply::expect("killed-waiter");
    let (host, client) = std::os::unix::net::UnixStream::pair().unwrap();
    assert!(crate::rpc::ReplyRegistry::register(token.clone(), host));
    // A real process holds the caller's end, and is killed.
    let mut waiter = std::process::Command::new("/bin/sleep")
        .arg("60")
        .stdin(std::process::Stdio::from(std::os::fd::OwnedFd::from(client)))
        .spawn()
        .unwrap();
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![child, running], timeout_secs: 600.0, response_file: token.clone(),
    });
    h.run_frames(1);
    assert_eq!(h.app.pending_agent_waits.len(), 1);
    waiter.kill().unwrap();
    waiter.wait().unwrap();
    h.app.record_child_agent_result(Some(parent), child_result(child));
    assert!(h.app.pending_agent_waits.is_empty(), "the dead wait is dropped");
    assert!(!h.app.pulled_child_results.contains(&child), "never delivered to it");
    assert_eq!(
        h.app.delivered_child_batches.get(&parent).map(Vec::len),
        Some(1),
        "the idle parent gets it now, not at the wait's deadline"
    );
}

/// The caller is connected but the reply cannot be written: nothing is
/// consumed, and the parent still gets the result.
#[test]
fn a_reply_that_cannot_be_written_consumes_nothing() {
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let child = h.add_focused_terminal();
    set_agent(&mut h, parent, AgentState::Working);
    let token = crate::testing::reply::expect("unwritable-waiter");
    let (host, _client) = std::os::unix::net::UnixStream::pair().unwrap();
    host.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(crate::rpc::ReplyRegistry::register(token.clone(), host));
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![child], timeout_secs: 600.0, response_file: token.clone(),
    });
    h.run_frames(1);
    h.app.record_child_agent_result(Some(parent), child_result(child));
    assert!(!h.app.pulled_child_results.contains(&child));
    assert_eq!(queued(&h, parent), 1);
}

/// The overlay hides the terminal, not the exit of its process.
#[test]
fn a_process_that_exits_under_an_overlay_ends_its_waits() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let pane = scripted_terminal(&mut h, tmp.path(), "printf 'up\\n'\nsleep 2\nexit 3");
    let reply = park_result_wait(&mut h, tmp.path(), pane);
    super::harness_tests::overlay_view_on(&mut h, pane, "cover");
    assert!(
        pump(&mut h, Duration::from_secs(8), |_| any_reply(&reply).is_some()),
        "still parked behind the overlay"
    );
    let reply = crate::testing::reply::json(&format!("{reply}.err"));
    assert!(reply["error"].as_str().unwrap().contains("exited (3)"), "{reply}");
    assert!(h.app.windows[0].panes[&pane].as_view().is_some(), "the overlay stays open");
}

/// The slot's last value counts even when the pane ended with that write.
#[test]
fn a_slot_wait_reads_the_last_value_when_its_pane_ends() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let _keep = h.add_focused_terminal();
    let pane = h.add_focused_terminal();
    let write = crate::testing::reply::expect("seed");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id: pane, slot_name: "status".into(), content: b"running".to_vec(),
        append: false, replace: true, response_file: write,
    });
    let reply = park_slot_wait(&mut h, tmp.path(), pane);
    let path = h.app.tracked_slot_path(pane, "status").unwrap();
    std::fs::write(path, b"done: ok").unwrap();
    close(&mut h, pane);
    h.run_frames(1);
    assert_eq!(std::fs::read(&reply).expect("the value, not an error"), b"done: ok");
}

fn agent_wait_reports_exit(h: &mut HostHarness, dir: &Path, pane: PaneId) {
    assert!(h.app.windows.iter().all(|window| !window.panes.contains_key(&pane)));
    let reply = crate::testing::reply::expect("after-delete");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![pane], timeout_secs: 30.0, response_file: reply.clone(),
    });
    let reply = answered(h, &reply);
    assert_eq!(reply["results"][0]["status"], "exited_unreported", "{reply}");
}

/// Move the focused terminal `pane` into a window of its own.
fn own_window(h: &mut HostHarness, pane: PaneId, context_id: u64) -> usize {
    let moved = h.app.windows[0].take_pane(pane).unwrap();
    let mut tiles = egui_tiles::Tiles::default();
    let root = tiles.insert_pane(pane);
    let mut panes = std::collections::HashMap::new();
    panes.insert(pane, moved);
    h.app.windows.push(crate::host::context::Window {
        name: "own".into(),
        path: h.workspace_root(),
        tree: egui_tiles::Tree::new("own_window", root, tiles),
        panes: panes.into(),
        focused_pane: Some(root),
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: 71_130_001,
        context_id,
        tree_history: Default::default(),
    });
    h.app.windows.len() - 1
}

#[test]
fn a_child_lost_with_its_window_has_exited_not_vanished() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let _keep = h.add_focused_terminal();
    let child = h.add_focused_terminal();
    let context = h.app.windows[0].context_id;
    let index = own_window(&mut h, child, context);
    h.app.delete_window(index);
    agent_wait_reports_exit(&mut h, tmp.path(), child);
}

#[test]
fn a_child_lost_with_its_context_has_exited_not_vanished() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let _keep = h.add_focused_terminal();
    let child = h.add_focused_terminal();
    let root = h.app.windows[0].context_id;
    h.app.router.push(crate::host::context::Context {
        name: "Child".to_string().into(),
        root: h.workspace_root(),
        description: None,
        context_id: 71_130_002,
        parent_id: Some(root),
        depth: 1,
        parked: false,
    });
    own_window(&mut h, child, 71_130_002);
    let index = h.app.router.position(|c| c.context_id == 71_130_002).unwrap();
    h.app.delete_context(index);
    agent_wait_reports_exit(&mut h, tmp.path(), child);
}

/// A terminal that prints the bytes of each file named on its input, so a
/// report reaches the host through the PTY as `agent report` writes it.
pub(super) fn reporting_terminal(h: &mut HostHarness, dir: &Path) -> PaneId {
    let pane = scripted_terminal(
        h,
        dir,
        "stty -echo\nprintf 'reporter-ready\\n'\nwhile read -r file; do cat \"$file\"; done",
    );
    assert!(pump(h, Duration::from_secs(10), |h| h
        .terminal_backend(pane)
        .capture_lines(10)
        .iter()
        .any(|line| line.contains("reporter-ready"))));
    // A focused pane's error report is dropped as seen; a worker's is not focused.
    h.add_focused_terminal();
    pane
}

/// The OSC 7501 `error` that `agent report` writes to its tty for `failed`,
/// `interrupted` and `exited_unreported`.
pub(super) fn osc_error(h: &mut HostHarness, dir: &Path, pane: PaneId) {
    let file = dir.join("osc");
    std::fs::write(
        &file,
        crate::program_status::emit::encode_report(
            Some("worker"),
            crate::program_status::State::Error,
            None,
            "plexi",
            Some("worker"),
            Some("harness exited without agent done"),
        ),
    )
    .unwrap();
    h.terminal_backend(pane).process_command(egui_term::BackendCommand::Write(
        format!("{}\n", file.display()).into_bytes(),
    ));
    assert!(
        pump(h, Duration::from_secs(10), |h| h.app.windows[0].panes[&pane]
            .as_terminal()
            .unwrap()
            .reported_7501
            .as_ref()
            .is_some_and(|report| report.state == AgentState::Failed)),
        "the OSC report never arrived"
    );
}

/// The real reporter sends `HarnessExit` and an OSC error, in either order,
/// for a hooked or hookless harness. Neither report, nor a message typed at the
/// dead agent, is a relaunch.
#[test]
fn the_whole_exit_report_ends_waits_and_is_never_a_relaunch() {
    for hooked in [true, false] {
        for osc_first in [true, false] {
            for state in ["failed", "exited_unreported"] {
                let case = format!("hooked={hooked} osc_first={osc_first} state={state}");
                let tmp = tempfile::tempdir().unwrap();
                let mut h = HostHarness::new();
                h.app.set_context_root(tmp.path().to_path_buf(), None);
                let pane = reporting_terminal(&mut h, tmp.path());
                h.app.windows[0]
                    .panes
                    .get_mut(&pane)
                    .unwrap()
                    .as_terminal_mut()
                    .unwrap()
                    .agent_harness = Some("codex".into());
                if hooked {
                    hook(&mut h, pane, "working", "UserPromptSubmit");
                }
                if osc_first {
                    osc_error(&mut h, tmp.path(), pane);
                }
                let parked = park_slot_wait(&mut h, tmp.path(), pane);
                harness_exit(&mut h, pane, state);
                if !osc_first {
                    osc_error(&mut h, tmp.path(), pane);
                }
                h.run_frames(2);
                let reply = crate::testing::reply::json(&format!("{parked}.err"));
                assert_eq!(reply["error_code"], "pane_ended", "{case}: {reply}");
                // `agent message` marks the dead agent Working.
                set_agent(&mut h, pane, AgentState::Working);
                std::thread::sleep(Duration::from_millis(1100));
                h.run_frames(2);
                assert!(h.app.pane_end_reason(pane).is_some(), "{case}: read as relaunched");
                let late = crate::testing::reply::expect("late");
                h.inject_ipc(HostRequest::AgentWait {
                    pane_ids: vec![pane], timeout_secs: 600.0, response_file: late.clone(),
                });
                h.run_frames(1);
                assert_eq!(crate::testing::reply::json(&late)["results"][0]["status"], state, "{case}");
                // A real relaunch clears it, even with the old OSC error standing.
                hook(&mut h, pane, "working", "UserPromptSubmit");
                assert!(h.app.pane_end_reason(pane).is_none(), "{case}: not relaunched");
            }
        }
    }
}


/// Dismissing a child's item clears it from view, not from the record.
#[test]
fn dismissing_a_failed_childs_item_does_not_revive_it() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let _parent = h.add_focused_terminal();
    let pane = h.add_focused_terminal();
    let mut outcome = child_result(pane);
    outcome.status = "failed".into();
    h.app.record_child_agent_result(None, outcome);
    assert!(h.app.dismiss_queue_bar(&format!("child-result-{pane}")), "no item to dismiss");
    assert!(h.app.pane_end_reason(pane).is_some(), "the end was forgotten");
    let reply = crate::testing::reply::expect("wait");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![pane], timeout_secs: 600.0, response_file: reply.clone(),
    });
    h.run_frames(1);
    assert_eq!(crate::testing::reply::json(&reply)["results"][0]["status"], "failed");
}

/// A dead caller's stream is pruned once it is old; its wait is dead all the same.
#[test]
fn a_killed_waiter_whose_stream_was_pruned_holds_nothing_back() {
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    let (child, running) = (h.add_focused_terminal(), h.add_focused_terminal());
    set_agent(&mut h, parent, AgentState::Idle);
    let token = crate::testing::reply::expect("pruned-waiter");
    let (host, client) = std::os::unix::net::UnixStream::pair().unwrap();
    crate::rpc::ReplyRegistry::register_aged(&token, host, Duration::from_secs(660));
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![child, running], timeout_secs: 3600.0, response_file: token.clone(),
    });
    h.run_frames(1);
    client.shutdown(std::net::Shutdown::Both).unwrap();
    drop(client);
    let (other, _other_client) = std::os::unix::net::UnixStream::pair().unwrap();
    let prune = crate::rpc::response_file("prune", "json");
    assert!(crate::rpc::ReplyRegistry::register(prune, other));
    assert_eq!(crate::rpc::ReplyRegistry::connected(&token), None, "pruned");
    h.app.record_child_agent_result(Some(parent), child_result(child));
    assert!(h.app.pending_agent_waits.is_empty(), "the pruned wait is dropped");
    assert_eq!(h.app.delivered_child_batches.get(&parent).map(Vec::len), Some(1));
}

/// An ephemeral worker that exited under an overlay follows its exit rule once
/// the overlay closes: gone on a clean exit, kept on a failure.
#[test]
fn an_ephemeral_exit_under_an_overlay_is_settled_when_it_closes() {
    for (code, stays) in [(0, false), (3, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let mut h = HostHarness::new();
        let _keep = h.add_focused_terminal();
        let pane = scripted_terminal(&mut h, tmp.path(), &format!("read -r line\nexit {code}"));
        let terminal =
            h.app.windows[0].panes.get_mut(&pane).unwrap().as_terminal_mut().unwrap();
        terminal.ephemeral = true;
        terminal.agent_harness = Some("codex".into());
        super::harness_tests::overlay_view_on(&mut h, pane, "cover");
        h.app.windows[0]
            .panes
            .get_mut(&pane)
            .and_then(Pane::terminal_incarnation_mut)
            .unwrap()
            .backend
            .process_command(egui_term::BackendCommand::Write(b"\n".to_vec()));
        assert!(pump(&mut h, Duration::from_secs(8), |h| h
            .app
            .terminal_incarnation(pane)
            .is_none_or(|terminal| terminal.exited)));
        h.run_frames(2);
        assert!(h.app.windows[0].panes[&pane].as_view().is_some(), "the overlay stays open");
        assert!(h.app.restore_overlay_replacement(0, pane));
        h.run_frames(3);
        let open = h.app.windows.iter().any(|window| window.panes.contains_key(&pane));
        assert_eq!(open, stays, "exit {code}");
    }
}
