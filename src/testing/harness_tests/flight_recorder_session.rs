use super::*;
use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
use crate::plexi_ai::tool_dispatch::{self, PluginEventSender, ToolCallResult};
use plexi_protocol::AiTool;
use std::time::{Duration, Instant};

fn pump_until(h: &mut HostHarness, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        h.run_frames(1);
        assert!(
            started.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(40)),
            "timed out waiting for the flight trace"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Two agent panes, an ask-gated `plugin call`, a desktop approval, and a
/// pane lifecycle plugin event must leave one ordered, complete session trace
/// that `debug session show --json` reconstructs.
#[test]
fn multi_pane_session_with_desktop_approval_writes_a_complete_ordered_trace() {
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let target = h.add_test_pane();
    let workspace = h.workspace_root();
    let context_id = h.app.windows[h.app.active_window].context_id;
    let profile = crate::config::config_dir();
    let mon = PermissionMonitor::for_profile(&profile).unwrap();

    for (pane, agent_session) in [(caller, "agent-sess-a"), (target, "agent-sess-b")] {
        h.inject_ipc(
            serde_json::from_value(serde_json::json!({
                "type": "set_agent_state", "pane_id": pane, "state": "working",
                "agent": "pi", "session_id": agent_session, "event": "SessionStart"
            }))
            .unwrap(),
        );
        h.hidden_frame();
    }

    let credential = mon.issue_pane_credential(&h.app.pane_authority(caller).unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let tool_timeout = crate::testing::load_aware_timeout(Duration::from_secs(5));
    tool_dispatch::register(
        target,
        crate::plexi_ai::tool_dispatch::ViewInstanceKey::detached(),
        "flight-probe".into(),
        vec![AiTool {
            name: "probe.todo".into(),
            description: "todo".into(),
            input_schema: serde_json::json!({"type":"object"}),
            output_schema: serde_json::json!({"type":"object"}),
            timeout_ms: Some(tool_timeout.as_millis().try_into().unwrap()),
            read_only: false,
        }],
        PluginEventSender::Channel(tx),
        crate::host::scope::ScopeOrigin {
            context_id,
            context_root: workspace.clone(),
            window_id: 1,
            pane_id: target,
            plugin_id: Some("flight-probe".into()),
        },
    );
    let reply = crate::testing::reply::expect("flight-reply");
    let request: plexi_protocol::HostRequest = serde_json::from_value(serde_json::json!({
        "type":"call_plugin_tool", "plugin_id":"flight-probe", "tool":"probe.todo",
        "input_json": r#"{"text":"Buy groceries"}"#,
        "call_credential": credential,
        "target_pane_id": target, "wait_approved": true, "response_file": reply,
    }))
    .unwrap();
    h.inject_from_pane(caller, request);
    pump_until(&mut h, || !mon.host_records().pending().is_empty());
    mon.approve_pending(
        &mon.host_records().pending()[0].pending_request_id,
        ApprovalChoice::Once,
    )
    .unwrap();
    let event: plexi_protocol::PlexiEvent =
        serde_json::from_str(&rx.recv_timeout(tool_timeout).unwrap()).unwrap();
    let plexi_protocol::PlexiEvent::ToolCall { call_id, .. } = event else {
        panic!("expected tool call");
    };
    tool_dispatch::resolve_pending(&call_id, ToolCallResult::ok(r#"{"added":true}"#));
    pump_until(&mut h, || crate::testing::reply::answered(&reply));
    tool_dispatch::unregister(target);

    let (session_id, skipped, timeline) =
        crate::cli::debug::build_show(&profile, Some("latest"), None, None)
            .expect("debug session show must reconstruct the trace");
    assert_eq!(session_id, mon.session_id());
    assert_eq!(skipped, 0);
    let position = |kind: &str| {
        timeline
            .iter()
            .position(|r| r["kind"] == kind)
            .unwrap_or_else(|| panic!("no {kind} row in {timeline:#?}"))
    };
    let lifecycle = timeline
        .iter()
        .position(|r| {
            r["kind"] == "timeline_event"
                && r["data"]["payload"]["provenance"]["session_id"] == "agent-sess-a"
        })
        .expect("pane lifecycle row carrying the agent session id");
    let requested = position("tool_call_requested");
    let ask = position("permission_ask");
    let decision = position("permission_decision");
    let used = position("permission_use");
    let completed = position("tool_call_completed");
    assert!(
        lifecycle < requested
            && requested < ask
            && ask < decision
            && decision < used
            && used < completed,
        "out of order: {timeline:#?}"
    );
    let seqs: Vec<u64> = timeline
        .iter()
        .map(|r| r["seq"].as_u64().unwrap())
        .collect();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "seq must increase: {seqs:?}"
    );
    assert!(timeline
        .iter()
        .all(|r| r["host_session_id"] == session_id.as_str()));
    assert!(timeline.iter().all(|r| r["ts"].as_str().is_some()));

    let call = timeline[requested]["call_id"].as_str().unwrap().to_string();
    for index in [ask, decision, used, completed] {
        assert_eq!(timeline[index]["call_id"], call.as_str());
    }
    assert_eq!(timeline[requested]["pane_id"], caller);
    assert_eq!(timeline[requested]["context_id"], context_id);
    assert_eq!(timeline[requested]["data"]["wait_approved"], true);
    assert_eq!(
        timeline[requested]["data"]["input"],
        format!(
            "<{} chars>",
            serde_json::json!({"text":"Buy groceries"})
                .to_string()
                .chars()
                .count()
        )
    );
    assert!(timeline[ask]["data"]["pending_request_id"]
        .as_str()
        .is_some());
    assert_eq!(timeline[decision]["data"]["choice"], "allow_once");
    assert_eq!(
        timeline[decision]["data"]["pending_request_id"],
        timeline[ask]["data"]["pending_request_id"]
    );
    assert_eq!(timeline[completed]["data"]["ok"], true);
    assert_eq!(
        timeline[completed]["data"]["output"],
        format!(
            "<{} chars>",
            serde_json::json!({"added":true})
                .to_string()
                .chars()
                .count()
        )
    );

    // --pane keeps the pane's own rows and the calls it made.
    let (_, _, pane_rows) =
        crate::cli::debug::build_show(&profile, None, Some(caller), None).unwrap();
    assert!(pane_rows.iter().any(|r| r["kind"] == "permission_decision"));
    assert!(pane_rows
        .iter()
        .all(|r| r["pane_id"] == caller || r["call_id"] == call.as_str()));

    let (rows, _) = crate::host::flight_recorder::read_session(&profile, &session_id).unwrap();
    let summary = crate::host::flight_recorder::summarize(&session_id, &rows);
    let agents = summary["agent_sessions"].as_array().unwrap();
    assert!(agents.iter().any(|a| a == "agent-sess-a"));
    assert!(agents.iter().any(|a| a == "agent-sess-b"));
}
