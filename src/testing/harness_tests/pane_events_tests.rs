use super::*;

fn add_view_pane_to_window(h: &mut HostHarness, window_id: u64, manifest_id: &str) {
    let win_idx = h
        .app
        .windows
        .iter()
        .position(|window| window.window_id == window_id)
        .expect("test window must exist");
    h.app.add_view_pane_in_window(win_idx, manifest_id);
}

/// Regression guard for #1601: capability/secret prompt TextEdit must retain
/// egui focus after CentralPanel renders. The secret TextEdit now carries a
/// stable `capability_secret_input` Id so the post-CentralPanel block can
/// target it by name.

#[test]
fn portal_context_state_refreshes_when_child_context_changes() {
    let mut h = HostHarness::new();
    let _root_pane = h.add_test_pane();
    let root_ctx_id = h.app.router.active().context_id;

    // Child context with its own window and one pane.
    let child_ctx_id = 77001u64;
    let child_win_id = 77002u64;
    h.app.router.push(crate::host::context::Context {
        name: "child".to_string().into(),
        root: std::path::PathBuf::from("/tmp/harness_2023_child"),
        description: None,
        context_id: child_ctx_id,
        parent_id: Some(root_ctx_id),
        depth: 1,
        parked: false,
    });
    h.app
        .context_active_window
        .insert(child_ctx_id, child_win_id);
    h.app.windows.push(crate::host::context::Window {
        name: String::new(),
        path: std::path::PathBuf::from("/tmp/harness_2023_child"),
        tree: egui_tiles::Tree::empty("harness_2023_child"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 0,
        grid_y: 0,
        window_id: child_win_id,
        context_id: child_ctx_id,
        tree_history: Default::default(),
    });
    add_view_pane_to_window(&mut h, child_win_id, "portal-child-one");

    // Portal pane in the active (root) window pointing at the child context.
    let portal_pane_id = 77200u64;
    {
        let win = &mut h.app.windows[0];
        let _ = win.tree.tiles.insert_pane(portal_pane_id);
        win.panes
            .insert(
                portal_pane_id,
                Pane::Portal(Box::new(crate::host::pane::PortalPane {
                    pane_id: portal_pane_id,
                    target_context_id: child_ctx_id,
                    context_state: None,
                })),
            )
            .unwrap();
    }

    let portal_state = |h: &HostHarness| {
        let win = &h.app.windows[0];
        match win.panes.get(&portal_pane_id) {
            Some(Pane::Portal(p)) => p.context_state.clone(),
            other => panic!("expected Portal pane, got {:?}", other.map(|p| p.id())),
        }
    };

    h.run_frames(1);
    let state = portal_state(&h).expect("context_state must be computed on first frame");
    assert_eq!(state.pane_count, 1, "child context starts with one pane");

    // Mutate the child context — add a second pane — and verify the portal
    // preview reflects it on the very next frame (no stale cache).
    add_view_pane_to_window(&mut h, child_win_id, "portal-child-two");
    h.run_frames(1);
    let state = portal_state(&h).expect("context_state must persist");
    assert_eq!(
        state.pane_count, 2,
        "portal preview must reflect a pane added to the child context on the next frame"
    );
}

/// The per-pane notification badge count must update on the next frame after
/// a notification arrives, and clear after it is removed.

#[test]
fn set_pip_status_drives_activity_dot_and_overrides_agent() {
    use plexi_protocol::{AgentState, HostRequest, PaneAgentState, PipStatus};

    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.run_frames(1);

    // Fresh view pane: no pip reported yet.
    assert_eq!(
        h.app.windows[0].panes.get(&pane).unwrap().pip_status(),
        None
    );

    // App reports red. pane_id is 0 on the wire; the host stamps the real pane.
    h.inject_ipc(HostRequest::SetPipStatus {
        pane_id: pane,
        status: PipStatus::Red,
    });
    h.run_frames(3);
    {
        let p = h.app.windows[0].panes.get(&pane).unwrap();
        assert_eq!(
            p.pip_status(),
            Some(PipStatus::Red),
            "host must stamp the pip on the sending pane (wire pane_id was 0)"
        );
        assert_eq!(
            p.effective_activity(),
            Some(&AgentState::Blocked),
            "red pip -> Blocked (red dot)"
        );
    }

    // Pip status wins over hook agent state: set a Working agent, then report green.
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .set_agent(Some(PaneAgentState {
            pane_id: pane,
            state: AgentState::Working,
            agent: "test".to_string(),
            detail: None,
            session_id: None,
        }));
    h.inject_ipc(HostRequest::SetPipStatus {
        pane_id: pane,
        status: PipStatus::Green,
    });
    h.run_frames(3);
    let p = h.app.windows[0].panes.get(&pane).unwrap();
    assert_eq!(
        p.effective_activity(),
        Some(&AgentState::Idle),
        "green pip -> Idle (green dot), overriding the Working agent state"
    );
    h.inject_ipc(HostRequest::SetPipStatus {
        pane_id: pane,
        status: PipStatus::Yellow,
    });
    h.run_frames(3);
    let p = h.app.windows[0].panes.get_mut(&pane).unwrap();
    assert_eq!(p.effective_activity(), Some(&AgentState::Working));
    assert!(
        !p.static_health_pip(),
        "an identified working agent still animates"
    );
    p.set_agent(None);
    assert!(
        p.static_health_pip(),
        "yellow plugin health keeps its color without an agent animation"
    );
}

/// Stint 0398: end-to-end counterpart of stint 0397's `canvas_transform`
/// unit test (`src/host/wasm_render.rs::canvas_click_inverts_fit_transform_to_canvas_space`).
/// That test drives a raw `UiTree` through the renderer directly; this test
/// drives a REAL process-view pane through the production `HostRequest::ClickPane`
/// dispatch — the exact path `plexi pane click` uses — and confirms the plugin on
/// the other side of the IPC bridge receives the correctly inverted
/// canvas-space coordinate for a `fit="contain"` (scaled + letterboxed) canvas.
///
/// `plugins/dev/canvas-click-probe` renders a bare `Canvas` with no chrome, so
/// its widget rect equals the pane's own rect — letting the test predict the
/// canvas-space landing point from the pane rect alone, by hand, with the
/// same `canvas_transform` formula (declared 360x440, fit=contain) stint
/// 0397's unit test used.
#[test]
fn click_pane_delivers_canvas_space_coordinate_through_fit_contain_transform() {
    let mut h = HostHarness::new();

    let pane_id = h.launch_dev_view("canvas-click-probe");

    let (win_idx, tile_id) = h
        .app
        .find_pane_in_any_window(pane_id)
        .expect("pane must be findable in a window");
    let pane_rect = h.app.windows[win_idx]
        .tree
        .tiles
        .rect(tile_id)
        .expect("pane must have a known rect after rendering");

    // Mirrors `canvas_transform` (src/host/wasm_render.rs) by hand: the probe
    // declares a 360x440 canvas with fit="contain" and no chrome, so the
    // canvas widget rect equals `pane_rect` exactly. Target canvas-space
    // point (90, 40) — the same target stint 0397's unit test used.
    let declared_w = 360.0_f32;
    let declared_h = 440.0_f32;
    let sx = pane_rect.width() / declared_w;
    let sy = pane_rect.height() / declared_h;
    let scale = sx.min(sy);
    let content_w = declared_w * scale;
    let content_h = declared_h * scale;
    let local_origin_x = (pane_rect.width() - content_w) / 2.0;
    let local_origin_y = (pane_rect.height() - content_h) / 2.0;
    let target_canvas_x = 90.0_f32;
    let target_canvas_y = 40.0_f32;
    let click_x = local_origin_x + target_canvas_x * scale;
    let click_y = local_origin_y + target_canvas_y * scale;

    let response_file = crate::testing::reply::expect("click-pane");
    h.inject_click(
        pane_id,
        click_x,
        click_y,
        "left",
        Some(response_file.clone()),
    );
    h.run_frames(1);

    let response = crate::testing::reply::json(&response_file);
    assert_eq!(response["ok"], true, "click dispatch failed: {response:?}");

    // The click's egui-level effect is synchronous, but delivery to the
    // Python subprocess and its reply round-trip the IPC pipe — poll for the
    // plugin's re-render to reflect it.
    let start = std::time::Instant::now();
    let mut observed: Option<(f64, f64)> = None;
    loop {
        h.run_frames(1);
        let state = h.app.windows[win_idx]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .map(|pane| pane.semantic_state());
        if let Some(state) = &state {
            for node in &state.nodes {
                for cmd in &node.canvas_commands {
                    if cmd.get("type").and_then(|v| v.as_str()) == Some("text") {
                        if let (Some(x), Some(y)) = (
                            cmd.get("x").and_then(|v| v.as_f64()),
                            cmd.get("y").and_then(|v| v.as_f64()),
                        ) {
                            observed = Some((x, y));
                        }
                    }
                }
            }
        }
        if observed.is_some() {
            break;
        }
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "plugin did not report the click's canvas-space coordinate in time"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    let (got_x, got_y) = observed.expect("click coordinate observed");
    assert!(
        (got_x - target_canvas_x as f64).abs() < 0.5,
        "expected canvas-space x near {target_canvas_x}, got {got_x}"
    );
    assert!(
        (got_y - target_canvas_y as f64).abs() < 0.5,
        "expected canvas-space y near {target_canvas_y}, got {got_y}"
    );
}

/// Stint 0510: drag counterpart of stint 0398's click e2e above. Drives a
/// REAL process-view pane (`plugins/dev/canvas-click-probe`) through the
/// production `HostRequest::DragPane` dispatch — the exact path
/// `plexi pane drag` and `HostHarness::inject_drag` use. The schedule is
/// delivered one frame at a time (press → moves → release), each sample
/// resolved against that frame's live canvas rect, and the guest's
/// re-rendered view must report the full trajectory: press and release in
/// canvas space plus every intermediate move.
#[test]
fn drag_pane_delivers_press_moves_release_through_canvas_transform() {
    let mut h = HostHarness::new();

    let pane_id = h.launch_dev_view("canvas-click-probe");

    let (win_idx, tile_id) = h
        .app
        .find_pane_in_any_window(pane_id)
        .expect("pane must be findable in a window");
    let pane_rect = h.app.windows[win_idx]
        .tree
        .tiles
        .rect(tile_id)
        .expect("pane must have a known rect after rendering");

    // Same hand-mirrored `fit="contain"` transform as the click e2e: the
    // probe's bare-canvas tree makes the widget rect equal the pane rect.
    let declared_w = 360.0_f32;
    let declared_h = 440.0_f32;
    let sx = pane_rect.width() / declared_w;
    let sy = pane_rect.height() / declared_h;
    let scale = sx.min(sy);
    let content_w = declared_w * scale;
    let content_h = declared_h * scale;
    let local_origin_x = (pane_rect.width() - content_w) / 2.0;
    let local_origin_y = (pane_rect.height() - content_h) / 2.0;
    let to_pane = |cx: f32, cy: f32| (local_origin_x + cx * scale, local_origin_y + cy * scale);
    let (from_canvas_x, from_canvas_y) = (90.0_f32, 40.0_f32);
    let (to_canvas_x, to_canvas_y) = (270.0_f32, 220.0_f32);
    let steps = 6u32;

    let response_file = crate::testing::reply::expect("drag-pane");
    h.inject_drag(
        pane_id,
        to_pane(from_canvas_x, from_canvas_y),
        to_pane(to_canvas_x, to_canvas_y),
        steps,
        "left",
        Some(response_file.clone()),
    );
    h.run_frames(1);
    let response = crate::testing::reply::json(&response_file);
    assert_eq!(response["ok"], true, "drag dispatch failed: {response:?}");
    assert_eq!(response["frames"], steps + 2, "unexpected schedule length");

    // Deliver the whole schedule, then poll the guest's re-render for the
    // completed drag record painted back as the `drag:` canvas text.
    let start = std::time::Instant::now();
    let mut drag_text: Option<String> = None;
    loop {
        h.run_frames(1);
        let state = h.app.windows[win_idx]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .map(|pane| pane.semantic_state());
        if let Some(state) = &state {
            for node in &state.nodes {
                for cmd in &node.canvas_commands {
                    if let Some(text) = cmd.get("text").and_then(|v| v.as_str()) {
                        if text.starts_with("drag:") {
                            drag_text = Some(text.to_string());
                        }
                    }
                }
            }
        }
        if drag_text.is_some() {
            break;
        }
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "plugin did not report a completed drag in time"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    let drag_text = drag_text.expect("drag record observed");
    assert!(
        drag_text.contains(&format!("press:{from_canvas_x:.2},{from_canvas_y:.2}")),
        "press endpoint missing/incorrect in {drag_text:?}"
    );
    assert!(
        drag_text.contains(&format!("release:{to_canvas_x:.2},{to_canvas_y:.2}")),
        "release endpoint missing/incorrect in {drag_text:?}"
    );
    assert!(
        drag_text.contains(&format!("moves:{steps}")),
        "expected every intermediate move to reach the guest in {drag_text:?}"
    );
}

/// Stint 0510: node-addressed drag endpoints resolve from the pane's cached
/// semantic bounds at dispatch and must fail loudly — named error, nothing
/// queued — when the node is absent or records no bounds. Process/WASM
/// semantic trees record no per-node bounds today, so both failure shapes
/// are exercised against the real canvas-click-probe pane.
#[test]
fn drag_pane_node_endpoints_fail_loudly_without_bounds() {
    let mut h = HostHarness::new();

    let pane_id = h.launch_dev_view("canvas-click-probe");

    // The canvas root's ref resolves, but the node has no recorded bounds.
    let root_ref = pane_semantics(&h, pane_id)
        .nodes
        .into_iter()
        .find(|n| n.id == "0")
        .and_then(|n| n.r#ref)
        .expect("canvas root ref");
    let response_file = crate::testing::reply::expect("drag-node-no-bounds");
    h.inject_node_drag(
        pane_id,
        &root_ref,
        &root_ref,
        4,
        "left",
        Some(response_file.clone()),
    );
    h.run_frames(1);
    let response = crate::testing::reply::json(&response_file);
    let error = response["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("no rendered bounds"),
        "expected a named no-bounds error, got {response:?}"
    );

    // A ref that names nothing in the current tree.
    let response_file = crate::testing::reply::expect("drag-node-missing");
    let missing = "9999.0123456789abcdef";
    h.inject_node_drag(
        pane_id,
        missing,
        missing,
        4,
        "left",
        Some(response_file.clone()),
    );
    h.run_frames(1);
    let response = crate::testing::reply::json(&response_file);
    let error = response["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("stale") && error.contains("is gone"),
        "expected a named stale-ref error, got {response:?}"
    );
}

/// Stint 0511: an emitted plugin event must land in the recorded event bus and
/// be assertable through `HostHarness::wait_for_plugin_event`. Drives the REAL
/// `plugins/dev/event-probe` process plugin: `KeyPane('e')` makes the guest emit
/// `probe.tick`, which flows guest → bridge → `HostRequest::EmitEvent` →
/// `PluginTimeline::record_event` — the exact path the scene `expect`
/// `event_stream` predicate reads.
#[test]
fn emitted_plugin_event_is_recorded_and_awaitable() {
    let mut h = HostHarness::new();

    let pane_id = h.launch_dev_view("event-probe");

    let response_file = crate::testing::reply::expect("key-pane");
    h.inject_ipc(plexi_protocol::HostRequest::KeyPane {
        pane_id,
        key: "e".to_string(),
        response_file: Some(response_file.clone()),
    });
    h.run_frames(2);
    let response = crate::testing::reply::json(&response_file);
    assert_eq!(response["ok"], true, "key dispatch failed: {response:?}");

    let record = h
        .wait_for_view_event(
            "probe.tick",
            Some("\"count\":1"),
            crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
        )
        .expect("probe.tick event recorded on the timeline");
    assert_eq!(record.event, "probe.tick");
    assert_eq!(record.resource_id, "probe-session");
    assert!(
        record.summary.contains("Probe tick 1"),
        "unexpected summary: {:?}",
        record.summary
    );
}

/// Stint 1285 (replaces the claimed-pane fallback pinned since 0724):
/// `PlexiApp::resolve_event_bus_caller` resolves the event-bus caller only
/// from the admitted socket caller. A pane named in the request is never an
/// input, so an unclassified caller resolves to nothing, and a pane caller
/// resolves to its own terminal's context and root.
#[test]
fn resolve_event_bus_caller_takes_the_admitted_caller_never_a_claim() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    let expected_origin = h
        .app
        .origin_for_pane(pane_id)
        .expect("the terminal must resolve an origin");

    assert_eq!(h.app.resolve_event_bus_caller(None), (None, None, None));

    let caller =
        h.app
            .classify_socket_peer(Some(&crate::broker::caller::PeerWitness::for_live_pids(&[
                h.shell_pid(pane_id),
            ])));
    let (resolved_pane_id, context_id, workspace_root) =
        h.app.resolve_event_bus_caller(Some(&caller));
    assert_eq!(resolved_pane_id, Some(pane_id));
    assert_eq!(context_id, Some(expected_origin.context_id));
    assert_eq!(workspace_root, Some(expected_origin.context_root));
}
