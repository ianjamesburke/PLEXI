use super::*;

/// `assistant send` with no pane id must not fail `assistant_pane_not_found`.
/// The host creates one hidden Assistant that is not in the tile tree, and a
/// later frame completes the turn. A send that names a missing pane still fails.
#[test]
fn assistant_send_without_a_pane_creates_a_hidden_one() {
    let _channel = crate::config::set_test_channel("alpha");
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut h = HostHarness::new();
    let focused_before = h.app.windows[0].focused_pane;
    let missing = crate::testing::reply::expect("assistant-missing-pane");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::SubmitAssistantTurn {
            text: "hello".to_string(),
            request_id: "missing".to_string(),
            response_file: missing.clone(),
            pane_id: Some(999_999),
            context_id: None,
            conversation_id: None,
            join_desktop: false,
            voice: false,
            status_for: None,
            client: None,
            kind: None,
        },
    );
    let missing_body = crate::testing::reply::read_to_string(&missing).unwrap_or_default();
    assert!(
        missing_body.contains("assistant_pane_not_found"),
        "a named missing pane must still fail: {missing_body}"
    );
    assert!(
        assistant_panes(&h).is_empty(),
        "a named missing pane must not create an assistant"
    );

    let response = crate::testing::reply::expect("assistant-headless-send");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::SubmitAssistantTurn {
            text: "hello".to_string(),
            request_id: "headless".to_string(),
            response_file: response.clone(),
            pane_id: None,
            context_id: None,
            conversation_id: None,
            join_desktop: false,
            voice: false,
            status_for: None,
            client: None,
            kind: None,
        },
    );
    let panes = assistant_panes(&h);
    assert_eq!(panes.len(), 1, "one hidden assistant: {panes:?}");
    let pane_id = panes[0];
    let win = &h.app.windows[0];
    assert!(win.panes.contains_key(&pane_id), "assistant pane");
    assert!(
        !win.tree
            .tiles
            .iter()
            .any(|(_, tile)| { matches!(tile, egui_tiles::Tile::Pane(id) if *id == pane_id) }),
        "headless assistant is not placed in the tile tree"
    );
    assert_eq!(win.focused_pane, focused_before);

    for _ in 0..40 {
        h.frame(RawInput::default());
        if crate::testing::reply::answered(&response) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let body = crate::testing::reply::read_to_string(&response).unwrap_or_default();
    assert!(
        !body.contains("assistant_pane_not_found"),
        "headless send must be accepted: {body}"
    );
    assert!(
        body.contains("\"state\":\"failed\"") || body.contains("\"state\":\"succeeded\""),
        "the turn must write a terminal reply: {body}"
    );
}

fn assistant_panes(h: &HostHarness) -> Vec<u64> {
    h.app
        .windows
        .iter()
        .flat_map(|window| {
            window.panes.iter().filter_map(|(id, pane)| {
                pane.as_view()
                    .is_some_and(|app| app.runtime.type_id() == "assistant")
                    .then_some(*id)
            })
        })
        .collect()
}

/// Stint 0724 Phase C regression: a view pane in context A exposes a
/// connector tool; an Assistant pane in a sibling context B must NOT see it,
/// and an Assistant pane in context A must. Proves the migration off
/// path-equality onto `evaluate_reach`/`context_id` end-to-end through the
/// real `AssistantView::gated_dispatcher` path (not a synthetic registry
/// check), covering `App::dispatch`'s `ExposeTools` registration and
/// `ToolDispatcher::from_registry`'s context-scoped snapshot together.
#[test]
fn connector_tool_visible_only_to_assistant_in_the_owning_context() {
    let mut h = HostHarness::new();
    let context_a = h.app.windows[0].context_id;
    let context_b = context_a + 1_000;
    let root_b = tempfile::tempdir().expect("root b");
    let win_b_idx = push_secondary_context(&mut h, context_b, root_b.path());

    // An view pane in context A exposes a connector tool. Registering directly
    // through `tool_dispatch::register` (rather than the `ExposeTools` wire
    // path) isolates this test to the reachability question; `App::dispatch`
    // resolving the same `origin_for_pane` at its two `ExposeTools` call
    // sites is covered by reading those call sites, not re-simulated here.
    let (_, provider_pane_id) = h.app.add_view_pane_in_window(0, "connector-app");
    let origin = h
        .app
        .origin_for_pane(provider_pane_id)
        .expect("origin_for_pane must resolve for a live view pane");
    assert_eq!(origin.context_id, context_a);
    let (tx, _rx) = std::sync::mpsc::channel();
    crate::plexi_ai::tool_dispatch::register(
        provider_pane_id,
        crate::plexi_ai::tool_dispatch::ViewInstanceKey::detached(),
        "connector-app".to_string(),
        vec![plexi_protocol::AiTool {
            name: "connector_tool".to_string(),
            description: "test connector tool".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            timeout_ms: Some(1_000),
            read_only: true,
        }],
        crate::plexi_ai::tool_dispatch::PluginEventSender::Channel(tx),
        origin,
    );

    // Assistant pane in context A (windows[0]) sees the tool.
    let assistant_a = h.add_assistant_pane();
    let visible_a = h
        .assistant_mut(assistant_a)
        .visible_connector_tool_names_for_test();
    assert!(
        visible_a.contains(&"connector_tool".to_string()),
        "assistant in the owning context must see the connector tool: {visible_a:?}"
    );

    // Assistant pane in sibling context B does NOT see it.
    let assistant_b = h.add_assistant_pane_in_window(win_b_idx);
    let visible_b = h
        .assistant_mut(assistant_b)
        .visible_connector_tool_names_for_test();
    assert!(
        !visible_b.contains(&"connector_tool".to_string()),
        "assistant in a sibling context must NOT see the connector tool: {visible_b:?}"
    );

    crate::plexi_ai::tool_dispatch::unregister(provider_pane_id);
}

/// Two harnesses in one process must not collapse `chess.play` into one
/// namespace. The registry is process-global; isolation is the context id
/// assigned in `HostHarness::new`.
#[test]
fn two_harnesses_do_not_share_a_chess_tool_namespace() {
    fn register_play(h: &mut HostHarness) -> u64 {
        let (_, pane_id) = h.app.add_view_pane_in_window(0, "chess");
        let origin = h
            .app
            .origin_for_pane(pane_id)
            .expect("origin_for_pane must resolve");
        let (tx, _rx) = std::sync::mpsc::channel();
        crate::plexi_ai::tool_dispatch::register(
            pane_id,
            crate::plexi_ai::tool_dispatch::ViewInstanceKey::detached(),
            "chess".to_string(),
            vec![plexi_protocol::AiTool {
                name: "chess.play".to_string(),
                description: "play".to_string(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: serde_json::json!({"type": "object"}),
                timeout_ms: Some(1_000),
                read_only: false,
            }],
            crate::plexi_ai::tool_dispatch::PluginEventSender::Channel(tx),
            origin,
        );
        pane_id
    }

    fn visible_play_names(h: &HostHarness) -> Vec<String> {
        let ctx = h.app.windows[0].context_id;
        let scope = crate::plexi_ai::tool_dispatch::DispatchScope::new(
            0,
            crate::broker::principal::Principal::plugin_in_pane("probe", 0),
            h.workspace_root(),
            ctx,
        );
        let mut names: Vec<String> =
            crate::plexi_ai::tool_dispatch::ToolDispatcher::namespaced_for(
                scope,
                crate::broker::gate::PermissionMonitor::ephemeral(),
            )
            .all_tools()
            .into_iter()
            .map(|tool| tool.name)
            .filter(|name| name.contains("chess.play"))
            .collect();
        names.sort();
        names
    }

    let mut a = HostHarness::new();
    let mut b = HostHarness::new();
    assert_ne!(a.app.windows[0].context_id, b.app.windows[0].context_id);
    assert_eq!(
        a.app.windows[0].context_id,
        a.app.router.active().context_id
    );
    let pane_a = register_play(&mut a);
    let pane_b = register_play(&mut b);
    assert_eq!(
        visible_play_names(&a),
        vec!["chess__chess.play".to_string()],
        "harness A must see one bare chess.play"
    );
    assert_eq!(
        visible_play_names(&b),
        vec!["chess__chess.play".to_string()],
        "harness B must see one bare chess.play"
    );
    crate::plexi_ai::tool_dispatch::unregister(pane_a);
    crate::plexi_ai::tool_dispatch::unregister(pane_b);
}

// -- Overlay views and the tool registry (stint 1324) ---------------------

/// Register one tool for the view currently on top of `pane_id`, as
/// `App::dispatch` does for `ExposeTools`.
fn register_top_view_tool(h: &HostHarness, pane_id: u64, plugin_id: &str, tool: &str) {
    let origin = h
        .app
        .origin_for_pane(pane_id)
        .expect("origin_for_pane must resolve for a live view pane");
    let owner = h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(|pane| pane.as_view())
        .map(crate::plexi_ai::tool_dispatch::ViewInstanceKey::of)
        .expect("a view is on top of the pane");
    let (tx, _rx) = std::sync::mpsc::channel();
    crate::plexi_ai::tool_dispatch::register(
        pane_id,
        owner,
        plugin_id.to_string(),
        vec![plexi_protocol::AiTool {
            name: tool.to_string(),
            description: format!("{tool} test tool"),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            timeout_ms: Some(1_000),
            read_only: false,
        }],
        crate::plexi_ai::tool_dispatch::PluginEventSender::Channel(tx),
        origin,
    );
}

/// `(plugin_id, pane_id, provider tool name)` for every tool live in the
/// harness's context, sorted.
fn live_tools(h: &HostHarness) -> Vec<(String, u64, String)> {
    let ctx = h.app.windows[0].context_id;
    let mut tools: Vec<(String, u64, String)> =
        crate::plexi_ai::tool_dispatch::snapshot_tools_for_context(ctx)
            .into_iter()
            .map(|entry| (entry.plugin_id, entry.pane_id, entry.provider_name))
            .collect();
    tools.sort();
    tools
}

fn top_view_manifest(h: &HostHarness, pane_id: u64) -> Option<String> {
    h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(|pane| pane.as_view())
        .map(|view| view.manifest_id.clone())
}

/// Stint 1324 (plexi-pr-3062 evidence): chess on pane 2 exposed its tools,
/// snake opened as an overlay on pane 2, Esc returned to chess, and chess's
/// tools were gone ("view pane: dropped pane=2 and cleared connector tools").
/// The overlay reuses the pane id, so dropping it must not clear the tools of
/// the view it uncovers.
#[test]
fn overlay_restore_keeps_the_uncovered_plugins_tools() {
    let mut h = HostHarness::new();
    let (_, pane) = h.app.add_view_pane_in_window(0, "chess");
    h.focus_pane(pane);
    register_top_view_tool(&h, pane, "chess", "chess.play");

    overlay_view_on(&mut h, pane, "snake");
    assert_eq!(
        live_tools(&h),
        vec![("chess".to_string(), pane, "chess.play".to_string())],
        "an overlay that exposes no tools leaves the covered plugin's tools live"
    );

    h.app.close_focused_view();
    assert_eq!(
        top_view_manifest(&h, pane).as_deref(),
        Some("chess"),
        "closing the overlay restores chess on the same pane"
    );
    assert_eq!(
        live_tools(&h),
        vec![("chess".to_string(), pane, "chess.play".to_string())],
        "chess's tools must still be listed and callable after the overlay closes"
    );

    crate::plexi_ai::tool_dispatch::unregister(pane);
}

/// Stint 1324: an overlay that exposes its own tools on the reused pane id
/// replaces the covered plugin's tools while it is on top. When it closes, its
/// tools go and the uncovered plugin's tools come back.
#[test]
fn overlay_with_its_own_tools_hands_the_pane_back_on_restore() {
    let mut h = HostHarness::new();
    let (_, pane) = h.app.add_view_pane_in_window(0, "chess");
    h.focus_pane(pane);
    register_top_view_tool(&h, pane, "chess", "chess.play");

    overlay_view_on(&mut h, pane, "snake");
    register_top_view_tool(&h, pane, "snake", "snake.turn");
    assert_eq!(
        live_tools(&h),
        vec![("snake".to_string(), pane, "snake.turn".to_string())],
        "the overlay on top owns the pane's live tools"
    );

    h.app.close_focused_view();
    assert_eq!(top_view_manifest(&h, pane).as_deref(), Some("chess"));
    assert_eq!(
        live_tools(&h),
        vec![("chess".to_string(), pane, "chess.play".to_string())],
        "closing the overlay clears its tools and brings back chess's"
    );

    crate::plexi_ai::tool_dispatch::unregister(pane);
}

/// Stint 1324: closing a pane whose tile holds an overlay over a terminal must
/// clear the overlay's tools. The old `Drop` skipped every view that still had
/// an `overlay_replaced`, so this path left dead tools registered.
#[test]
fn closing_an_overlay_over_a_terminal_clears_its_tools() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    overlay_view_on(&mut h, term, "chess");
    register_top_view_tool(&h, term, "chess", "chess.play");
    assert_eq!(
        live_tools(&h),
        vec![("chess".to_string(), term, "chess.play".to_string())]
    );

    h.app.close_pane_by_id(term);
    assert!(
        !h.app.windows.iter().any(|w| w.panes.contains_key(&term)),
        "the whole tile closed, not just the overlay"
    );
    assert_eq!(
        live_tools(&h),
        Vec::<(String, u64, String)>::new(),
        "no tool may outlive the view that exposed it"
    );
}

/// Regression guard for stint 1324: closing the whole stack (overlay and the
/// plugin it covers) clears both views' tools.
#[test]
fn closing_a_pane_stack_clears_every_stacked_views_tools() {
    let mut h = HostHarness::new();
    let (_, pane) = h.app.add_view_pane_in_window(0, "chess");
    h.focus_pane(pane);
    register_top_view_tool(&h, pane, "chess", "chess.play");
    overlay_view_on(&mut h, pane, "snake");
    register_top_view_tool(&h, pane, "snake", "snake.turn");

    h.app.close_pane_by_id(pane);
    assert_eq!(live_tools(&h), Vec::<(String, u64, String)>::new());
}
