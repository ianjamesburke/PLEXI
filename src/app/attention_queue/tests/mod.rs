use super::*;
use crate::broker::gate::{NeedsYouFile, NeedsYouKind, PermissionMonitor};
use crate::testing::HostHarness;

mod agent_ask_tests;
mod building_tests;
mod decision_tests;
mod input_tests;
mod navigation_tests;
mod question_tests;
mod render_tests;

fn add_unparented_agent(h: &mut HostHarness) -> u64 {
    let (pane_id, _) = h
        .app
        .spawn_agent_worker_pane(
            "reviewer", "codex", "sleep 30", "", None, false, None, None, None, None, false, None,
        )
        .unwrap();
    pane_id
}

fn ask_from_pane(h: &mut HostHarness, pane_id: u64, question: &str) -> serde_json::Value {
    let response = crate::testing::reply::expect("ask");
    h.inject_from_pane(
        pane_id,
        plexi_protocol::HostRequest::AgentAsk {
            pane_id,
            question: question.into(),
            response_file: response.clone(),
        },
    );
    h.hidden_frame();
    serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
}

fn file_ask(h: &mut HostHarness, pane: u64, choices: &[&str]) -> String {
    let payload = serde_json::json!({"summary": "Tea or coffee?", "choices": choices});
    let ask = needs_you_call(h, pane, "ask", &payload);
    ask["id"].as_str().unwrap_or_else(|| panic!("{ask}")).into()
}

fn is_open(h: &HostHarness, id: &str) -> bool {
    PermissionMonitor::for_profile(h.profile_dir())
        .unwrap()
        .host_records()
        .question(id)
        .is_some_and(|row| row.resolution.is_none())
}

fn needs_you_call(
    h: &mut HostHarness,
    pane: u64,
    op: &str,
    payload: &serde_json::Value,
) -> serde_json::Value {
    let origin = h.origin_from_pane(pane);
    let response = crate::testing::reply::expect(op);
    h.app.handle_needs_you_api(op, payload, &origin, &response);
    serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
}

fn report_state(
    h: &mut HostHarness,
    pane_id: u64,
    state: plexi_protocol::AgentState,
    event: Option<&str>,
) {
    h.inject_from_pane(
        pane_id,
        plexi_protocol::HostRequest::SetAgentState {
            pane_id,
            state,
            agent: "pi".into(),
            detail: None,
            session_id: None,
            event: event.map(str::to_string),
            blocked_reason: None,
            hook: None,
        },
    );
    h.hidden_frame();
}
