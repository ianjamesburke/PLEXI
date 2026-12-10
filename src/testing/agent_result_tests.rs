//! An agent that exits without `agent done` has no result (stint 1130).
//!
//! Every exit here is the real reporter's: `HarnessExit` and the OSC 7501 error
//! through the PTY, in both orders, for a hooked and a hookless harness.
use super::agent_submission_tests::{
    harness_exit, hook, osc_error, reporting_terminal, set_agent,
};
use super::harness_tests::{overlay_view_on};
use super::HostHarness;
use plexi_host_model::model::PaneId;
use plexi_protocol::{AgentState, HostRequest};
use serde_json::json;
use std::path::Path;

const REPORTERS: [(bool, bool); 4] = [(true, true), (true, false), (false, true), (false, false)];

struct Worker {
    h: HostHarness,
    tmp: tempfile::TempDir,
    pane: PaneId,
    parent: PaneId,
    osc_first: bool,
    case: String,
}

/// A worker pane with a working parent, before its harness exits.
fn worker((hooked, osc_first): (bool, bool)) -> Worker {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let parent = h.add_focused_terminal();
    set_agent(&mut h, parent, AgentState::Working);
    let pane = reporting_terminal(&mut h, tmp.path());
    let terminal = h.app.windows[0].panes.get_mut(&pane).unwrap().as_terminal_mut().unwrap();
    terminal.agent_harness = Some("codex".into());
    terminal.parent_pane_id = Some(parent);
    if hooked {
        hook(&mut h, pane, "working", "UserPromptSubmit");
    }
    let case = format!("hooked={hooked} osc_first={osc_first}");
    Worker { h, tmp, pane, parent, osc_first, case }
}

impl Worker {
    fn exit(&mut self) {
        if self.osc_first {
            osc_error(&mut self.h, self.tmp.path(), self.pane);
        }
        harness_exit(&mut self.h, self.pane, "exited_unreported");
        if !self.osc_first {
            osc_error(&mut self.h, self.tmp.path(), self.pane);
        }
        self.h.run_frames(2);
    }

    fn read_result(&mut self, name: &str, wait: bool) -> String {
        let reply = crate::testing::reply::expect(name);
        self.h.inject_ipc(HostRequest::PaneResultRead {
            pane_id: self.pane,
            wait,
            timeout_secs: 600.0, turn: None,
            response_file: reply.clone(),
        });
        self.h.run_frames(1);
        reply
    }

    fn take_queue(&mut self) -> Vec<crate::workspace::QueuedChildResult> {
        let panes = &mut self.h.app.windows[0].panes;
        std::mem::take(
            &mut panes
                .get_mut(&self.parent)
                .unwrap()
                .as_terminal_mut()
                .unwrap()
                .pending_child_results,
        )
    }

    fn commit(&mut self) -> serde_json::Value {
        let reply = crate::testing::reply::expect("done");
        self.h.inject_ipc(HostRequest::AgentDone {
            pane_id: self.pane,
            result: Some(r#"{"verdict":"PASS"}"#.into()),
            summary: Some("verified".into()),
            response_file: reply.clone(),
        });
        self.h.run_frames(1);
        crate::testing::reply::json(&reply)
    }

    fn state(&self) -> Option<AgentState> {
        let terminal = self.h.app.windows[0].panes[&self.pane].as_terminal().unwrap();
        terminal.agent.as_ref().map(|agent| agent.state.clone())
    }
}

fn unreported(path: &str, case: &str) -> serde_json::Value {
    assert!(!crate::testing::reply::answered(path), "{case}: delivered on the exit-0 channel");
    let reply = crate::testing::reply::json(&format!("{path}.err"));
    assert_eq!(reply["error_code"], "exited_unreported", "{case}: {reply}");
    assert_eq!(reply["unvalidated_output"]["unvalidated"], true, "{case}: {reply}");
    reply
}

#[test]
fn unvalidated_final_output_is_never_a_successful_result() {
    for reporter in REPORTERS {
        let mut w = worker(reporter);
        let parked = w.read_result("parked", true);
        w.exit();
        unreported(&parked, &w.case);
        assert!(w.take_queue().is_empty(), "{}: told by the wait and the queue", w.case);
        for (name, wait) in [("late", false), ("late-wait", true)] {
            let late = w.read_result(name, wait);
            unreported(&late, &w.case);
        }
        // `agent message` marks the dead agent Working; it is still dead.
        set_agent(&mut w.h, w.pane, AgentState::Working);
        let messaged = w.read_result("messaged", true);
        unreported(&messaged, &w.case);
        assert!(w.h.app.pending_result_waits.is_empty(), "{}", w.case);
        assert!(w.h.app.pane_results[&w.pane].committed.is_none());
    }
}

/// A repeat refreshes the output and answers whoever is waiting now; only the
/// parent is told once, and the pane never reads as completed.
#[test]
fn a_repeated_unreported_exit_answers_waiters_and_tells_the_parent_once() {
    for reporter in REPORTERS {
        let mut w = worker(reporter);
        w.exit();
        assert_eq!(w.take_queue().len(), 1, "{}", w.case);
        set_agent(&mut w.h, w.pane, AgentState::Working);
        let call = crate::testing::reply::expect("call");
        w.h.app.park_agent_tool_wait(w.pane, &call);
        w.h.app.pane_results.get_mut(&w.pane).unwrap().unvalidated = Some(json!({"stale": true}));
        w.exit();
        let reply = crate::testing::reply::json(&call);
        assert_eq!(reply["status"], "exited_unreported", "{}: {reply}", w.case);
        assert!(w.take_queue().is_empty(), "{}: told twice", w.case);
        assert_eq!(w.state(), Some(AgentState::ExitedUnreported), "{}", w.case);
        let late = w.read_result("late", true);
        assert!(unreported(&late, &w.case)["unvalidated_output"]["stale"].is_null());
    }
}

/// A second exit after a relaunch is a new outcome, and the parent hears it.
#[test]
fn a_second_exit_after_a_relaunch_is_reported() {
    for reporter in REPORTERS {
        let mut w = worker(reporter);
        w.exit();
        assert_eq!(w.take_queue().len(), 1, "{}", w.case);
        let item = format!("child-result-{}", w.pane);
        w.h.app.attention_queue.dismissed_ids.insert(item.clone());
        hook(&mut w.h, w.pane, "working", "SessionStart");
        assert!(!w.h.app.attention_queue.dismissed_ids.contains(&item), "{}", w.case);
        let parked = w.read_result("parked", true);
        assert!(!Path::new(&format!("{parked}.err")).exists(), "{}: still dead", w.case);
        w.h.app.pending_result_waits.clear();
        harness_exit(&mut w.h, w.pane, "exited_unreported");
        let queued = w.take_queue();
        assert_eq!(queued.len(), 1, "{}: the second exit was dropped", w.case);
    }
}

/// An agent working in the pane again can still commit, and its parent gets
/// that result.
#[test]
fn a_relaunched_agents_validated_result_reaches_its_parent() {
    for reporter in REPORTERS {
        let mut w = worker(reporter);
        w.exit();
        w.take_queue();
        // Reading the diagnostics marks that outcome delivered.
        w.read_result("seen", false);
        hook(&mut w.h, w.pane, "working", "UserPromptSubmit");
        let parked = w.read_result("parked", true);
        assert_eq!(w.commit()["ok"], true, "{}", w.case);
        assert_eq!(
            crate::testing::reply::json(&parked),
            json!({"turn": 1, "result": {"verdict":"PASS"}}),
            "{}",
            w.case
        );
        assert!(w.h.app.pane_results[&w.pane].unvalidated.is_none());
    }
}

#[test]
fn a_relaunched_agents_result_is_queued_for_its_parent() {
    for reporter in REPORTERS {
        let mut w = worker(reporter);
        w.exit();
        w.take_queue();
        w.read_result("seen", false);
        hook(&mut w.h, w.pane, "working", "UserPromptSubmit");
        assert_eq!(w.commit()["ok"], true, "{}", w.case);
        let queued = w.take_queue();
        assert_eq!(queued.len(), 1, "{}: the parent never heard", w.case);
        assert_eq!(queued[0].status, "completed", "{}", w.case);
    }
}

/// A caller blocked on the child is told it failed, with the output labelled.
#[test]
fn a_blocked_agent_call_is_not_ok_after_an_unreported_exit() {
    for reporter in REPORTERS {
        let mut w = worker(reporter);
        let reply = crate::testing::reply::expect("call");
        w.h.app.park_agent_tool_wait(w.pane, &reply);
        w.exit();
        let reply = crate::testing::reply::json(&reply);
        assert_eq!(reply["ok"], false, "{}: {reply}", w.case);
        assert_eq!(reply["status"], "exited_unreported");
        assert!(reply["result"].is_null(), "{}: {reply}", w.case);
        assert_eq!(reply["unvalidated_output"]["unvalidated"], true, "{reply}");
    }
}

/// Everything that hands the outcome on says it is output, not a result.
#[test]
fn an_unvalidated_outcome_is_labelled_where_it_is_shown() {
    for reporter in REPORTERS {
        let mut w = worker(reporter);
        w.exit();
        let batch = crate::app::PlexiApp::format_batched_child_results(&w.take_queue());
        assert!(batch.contains("unvalidated output, not a result"), "{}: {batch}", w.case);
        let wait = crate::testing::reply::expect("wait");
        w.h.inject_ipc(HostRequest::AgentWait {
            pane_ids: vec![w.pane],
            timeout_secs: 30.0,
            response_file: wait.clone(),
        });
        w.h.run_frames(1);
        let outcome = crate::testing::reply::json(&wait)["results"][0].clone();
        assert!(outcome["result"].is_null(), "{}: {outcome}", w.case);
        assert_eq!(outcome["unvalidated_output"]["unvalidated"], true, "{outcome}");
    }
}

/// The output and the parent are read from the worker, not its overlay.
#[test]
fn an_unreported_exit_under_an_overlay_reaches_the_parent() {
    let mut w = worker((true, false));
    overlay_view_on(&mut w.h, w.pane, "cover");
    harness_exit(&mut w.h, w.pane, "exited_unreported");
    assert_eq!(w.take_queue().len(), 1);
    let late = w.read_result("late", true);
    unreported(&late, &w.case);
}

/// The wait that parked before the exit and is served after the process ended
/// still hears about the output, not just that the pane ended.
#[test]
fn an_unreported_exit_outranks_the_pane_ending() {
    let mut w = worker((false, true));
    w.exit();
    w.h.app.pending_result_waits.push(crate::app::pane_wait::PendingResultWait {
        pane_id: w.pane,
        response_file: crate::testing::reply::expect("served"),
        expires_at: std::time::Instant::now() + std::time::Duration::from_secs(600),
    });
    let reply = w.h.app.pending_result_waits[0].response_file.clone();
    w.h.run_frames(1);
    unreported(&reply, &w.case);
}

/// The status decides, not the JSON: a committed result may say anything.
#[test]
fn a_committed_result_that_says_unvalidated_is_a_result() {
    for reporter in REPORTERS {
        let mut w = worker(reporter);
        let odd = json!({"unvalidated": true});
        let done = crate::testing::reply::expect("done");
        w.h.inject_ipc(HostRequest::AgentDone {
            pane_id: w.pane,
            result: Some(odd.to_string()),
            summary: None,
            response_file: done.clone(),
        });
        w.h.run_frames(1);
        assert_eq!(crate::testing::reply::json(&done)["ok"], true);
        let row = fleet_row(&w);
        assert_eq!((row.result, row.result_unvalidated), (Some(odd.clone()), false), "{}", w.case);
        let batch = crate::app::PlexiApp::format_batched_child_results(&w.take_queue());
        assert!(!batch.contains("not a result"), "{batch}");
        let wait = crate::testing::reply::expect("wait");
        w.h.inject_ipc(HostRequest::AgentWait {
            pane_ids: vec![w.pane],
            timeout_secs: 30.0,
            response_file: wait.clone(),
        });
        w.h.run_frames(1);
        let outcome = crate::testing::reply::json(&wait)["results"][0].clone();
        assert_eq!(outcome["result"], odd, "{outcome}");
        assert!(outcome.get("unvalidated_output").is_none(), "{outcome}");
    }
}

fn fleet_row(w: &Worker) -> crate::agent::fleet::AgentRow {
    w.h.app
        .agents_view(plexi_protocol::FleetFilter::All)
        .tasks
        .iter()
        .flat_map(|task| task.rows.iter())
        .find(|row| row.pane_id == w.pane)
        .cloned()
        .expect("the worker's row")
}

#[test]
fn the_fleet_row_says_its_value_is_output() {
    let mut w = worker((true, true));
    w.exit();
    assert!(fleet_row(&w).result_unvalidated);
}

/// A failed exit is its own outcome, without an earlier exit's output.
#[test]
fn a_failed_exit_drops_an_earlier_exits_output() {
    for reporter in REPORTERS {
        let mut w = worker(reporter);
        w.exit();
        harness_exit(&mut w.h, w.pane, "failed");
        assert!(w.h.app.pane_results[&w.pane].unvalidated.is_none(), "{}", w.case);
        let late = w.read_result("late", true);
        let reply = crate::testing::reply::json(&format!("{late}.err"));
        assert_eq!(reply["error_code"], "pane_ended", "{}: {reply}", w.case);
    }
}

/// A repeat that finds no terminal keeps the output already saved.
#[test]
fn a_repeat_without_a_terminal_keeps_the_saved_output() {
    let mut w = worker((true, true));
    w.exit();
    w.h.app.pane_results.get_mut(&w.pane).unwrap().unvalidated =
        Some(json!({"unvalidated": true, "text": "last words"}));
    w.h.inject_ipc(HostRequest::ClosePane { pane_id: w.pane, response_file: None });
    w.h.run_frames(2);
    harness_exit(&mut w.h, w.pane, "exited_unreported");
    let saved = w.h.app.pane_results[&w.pane].unvalidated.clone();
    assert_eq!(saved.unwrap()["text"], "last words");
}
