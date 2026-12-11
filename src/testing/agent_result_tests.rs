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

/// Stint 1950: moved from the deleted approval keyboard module; the bell's
/// Done row replaces its keyboard step.
#[test]
fn human_started_agent_done_surfaces_persists_opens_from_the_bell_and_survives_close() {
    let mut h = HostHarness::new();
    let root = h.workspace_root();
    h.app.set_context_root(root.clone(), None);
    let (pane_id, _) = h
        .app
        .spawn_agent_worker_pane(
            "researcher",
            "pi",
            "sleep 30",
            "Audit auth",
            None,
            false,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .unwrap();
    if let Some((wi, _)) = h.app.find_pane_in_any_window(pane_id) {
        if let Some(crate::host::pane::Pane::Terminal(t)) =
            h.app.windows[wi].panes.get_mut(&pane_id)
        {
            t.spawned_by = Some("human".to_string());
            t.agent_session_id = Some("sess-0962".to_string());
            t.initial_cwd = Some(root.clone());
        }
    }
    h.app.agent_attention.pending_os.clear();

    let done_reply = crate::testing::reply::expect("done");
    h.inject_ipc(plexi_protocol::HostRequest::AgentDone {
        pane_id,
        result: Some("{\"answer\":\"42\"}".into()),
        summary: Some("Audit complete".into()),
        response_file: done_reply.clone(),
    });
    h.hidden_frame();

    let reply: serde_json::Value =
        serde_json::from_str(&crate::testing::reply::read_to_string(&done_reply).unwrap()).unwrap();
    assert_eq!(reply["ok"], true);
    let md_path = std::path::PathBuf::from(reply["result_path"].as_str().unwrap());
    let json_path = std::path::PathBuf::from(reply["json_path"].as_str().unwrap());
    assert!(md_path.exists(), "RESULT.md must be persisted on disk");
    assert!(json_path.exists(), "result.json must be persisted on disk");
    assert!(std::fs::read_to_string(&md_path)
        .unwrap()
        .contains("Audit complete"));

    // OS notification queued for human-started completed agent.
    h.app.agent_attention.reports.remove(&pane_id);
    h.app.report_agent_attention(
        pane_id,
        &plexi_protocol::AgentState::Completed,
        Some("Audit complete"),
    );
    assert!(
        h.app
            .agent_attention
            .pending_os
            .iter()
            .any(|(id, state, _)| {
                id.number() == pane_id && *state == plexi_protocol::AgentState::Completed
            }),
        "human-started agent done must queue an OS notification"
    );

    // AgentDone NeedsYou item is open with "<agent> done: <summary>".
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let open = monitor.host_records().open();
    let done_item = open
        .iter()
        .find(|r| r.kind == crate::broker::gate::NeedsYouKind::AgentDone)
        .expect("human-started agent done must file a NeedsYouKind::AgentDone item");
    assert_eq!(done_item.summary, "researcher done: Audit complete");

    // Agent state remains Completed (not overridden to NeedsYou).
    let agent_input = h
        .app
        .agent_inputs()
        .into_iter()
        .find(|a| a.pane_id == pane_id)
        .unwrap();
    assert_eq!(agent_input.state, plexi_protocol::AgentState::Completed);

    // Stint 1950: opening the bell's Done row closes the notice and marks the agent seen.
    h.app.sync_attention_queue();
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == done_item.id)
        .expect("the bell lists the agent-done row")
        .clone();
    h.app.activate_attention_bar(&bar);
    assert!(
        monitor
            .host_records()
            .open()
            .iter()
            .all(|r| r.id != done_item.id),
        "opening the done row settles its AgentDone item"
    );
    assert!(
        h.app
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane_id))
            .and_then(|p| p.as_terminal())
            .is_some_and(|t| t.fleet_seen),
        "opening the done row marks the agent seen"
    );

    // Close the pane and verify `read_persisted_agent_result_in` still resolves by pane_id, session_id, role, and latest.
    h.app.close_pane_by_id(pane_id);
    for selector in [
        None,
        Some(pane_id.to_string()),
        Some("sess-0962".to_string()),
        Some("researcher".to_string()),
    ] {
        let (_, _, persisted) = crate::cli::agent::read_persisted_agent_result_in(
            selector.as_deref(),
            Some(&root),
            &crate::config::config_dir(),
        )
        .expect("persisted result must remain readable after pane close");
        assert_eq!(persisted["summary"], "Audit complete");
        assert_eq!(persisted["result"]["answer"], "42");
    }

    // Verify a child agent with a parent agent does NOT file a human AgentDone item.
    let (parent, _) = h
        .app
        .spawn_agent_worker_pane(
            "lead",
            "pi",
            "sleep 30",
            "Lead task",
            None,
            false,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .unwrap();
    let (child, _) = h
        .app
        .spawn_agent_worker_pane(
            "worker",
            "pi",
            "sleep 30",
            "Subtask",
            None,
            true,
            Some(parent),
            None,
            None,
            None,
            false,
            None,
        )
        .unwrap();
    let child_reply = crate::testing::reply::expect("child_done");
    h.inject_ipc(plexi_protocol::HostRequest::AgentDone {
        pane_id: child,
        result: Some("{\"sub\":1}".into()),
        summary: Some("Child done".into()),
        response_file: child_reply.clone(),
    });
    h.hidden_frame();
    assert!(
        monitor
            .host_records()
            .open()
            .iter()
            .all(|r| r.kind != crate::broker::gate::NeedsYouKind::AgentDone
                || r.id == done_item.id),
        "child agent with parent agent must not file a human AgentDone attention item"
    );
}
