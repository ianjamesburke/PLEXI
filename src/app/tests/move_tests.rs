//! `move_pane_into_child_context`: one existing pane joins an existing direct
//! child context (stint 2131).

use super::context_tests::ipc_json_reply;
use crate::testing::HostHarness;

/// Parent context with views `[a, b, c]`, one column each, and `a` wrapped
/// into a child. The parent is active again. Returns `([a, b, c], parent, child)`.
fn parent_with_child(h: &mut HostHarness) -> ([u64; 3], u64, u64) {
    let panes = [h.add_test_pane(), h.add_test_pane(), h.add_test_pane()];
    let parent = h.app.router.active().context_id;
    h.app
        .set_context_columns(parent, panes.iter().map(|p| vec![*p]).collect());
    h.run_frames(2);
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[panes[0]], panes[0], Some("child".into())));
    let child = h.app.router.active().context_id;
    enter(h, parent);
    (panes, parent, child)
}

/// Make `context` the active one, as the person navigating there would.
fn enter(h: &mut HostHarness, context: u64) {
    let idx = h.app.router.position(|c| c.context_id == context).unwrap();
    h.app.switch_workspace(idx);
    assert_eq!(h.app.router.active().context_id, context);
}

fn window_of(h: &HostHarness, context: u64) -> &crate::host::context::Window {
    h.app
        .windows
        .iter()
        .find(|w| w.context_id == context)
        .unwrap()
}

fn strip_panes(h: &HostHarness, context: u64) -> Vec<Vec<u64>> {
    h.app
        .strip_for_context(context)
        .columns
        .iter()
        .map(|col| col.panes.clone())
        .collect()
}

fn runtime_of(h: &HostHarness, context: u64, pane: u64) -> *const () {
    &window_of(h, context).panes[&pane]
        .as_view()
        .unwrap()
        .runtime as *const _ as *const ()
}

/// Everything a refused move must leave alone.
fn snapshot(h: &HostHarness) -> serde_json::Value {
    let windows: Vec<_> = h
        .app
        .windows
        .iter()
        .map(|w| {
            let mut panes: Vec<_> = w.panes.keys().copied().collect();
            panes.sort_unstable();
            serde_json::json!({
                "window": w.window_id,
                "context": w.context_id,
                "tree": serde_json::to_value(&w.tree).unwrap(),
                "focus": format!("{:?}", w.focused_pane),
                "panes": panes,
            })
        })
        .collect();
    let router: Vec<_> = h
        .app
        .router
        .iter()
        .map(|c| serde_json::json!([c.context_id, c.parent_id, c.depth]))
        .collect();
    let strips: Vec<_> = h
        .app
        .router
        .iter()
        .map(|c| strip_panes(h, c.context_id))
        .collect();
    serde_json::json!({
        "windows": windows,
        "router": router,
        "strips": strips,
        "active": [h.app.router.active().context_id, h.app.active_window],
    })
}

#[test]
fn move_into_existing_child_keeps_identity_and_appends_a_column() {
    let mut h = HostHarness::new();
    let ([a, b, c], parent, child) = parent_with_child(&mut h);
    let child_tile_of_a = window_of(&h, child).tree.tiles.find_pane(&a).unwrap();
    let runtime = runtime_of(&h, parent, b);
    assert_eq!(strip_panes(&h, child), vec![vec![a]]);

    assert_eq!(
        h.app.move_pane_into_child_context(b, child),
        Ok("child".to_string())
    );

    assert_eq!(
        runtime_of(&h, child, b),
        runtime,
        "the pane moves, never respawns"
    );
    assert_eq!(strip_panes(&h, child), vec![vec![a], vec![b]]);
    let child_window = window_of(&h, child);
    assert_eq!(
        child_window.tree.tiles.find_pane(&a),
        Some(child_tile_of_a),
        "the child's original pane keeps its tile"
    );
    assert!(child_window.panes.contains_key(&a) && child_window.panes.contains_key(&b));
    let parent_window = window_of(&h, parent);
    assert!(!parent_window.panes.contains_key(&b));
    assert!(parent_window.tree.tiles.find_pane(&b).is_none());
    assert_eq!(
        parent_window.panes.len(),
        2,
        "the parent keeps {c} and its portal"
    );
    assert!(parent_window.panes.contains_key(&c));
    assert_eq!(strip_panes(&h, parent), vec![vec![c]]);
}

#[test]
fn move_leaves_the_active_context_and_its_focus_alone() {
    let mut h = HostHarness::new();
    let ([a, b, _c], parent, child) = parent_with_child(&mut h);
    // The person is inside the child while a pane of the parent moves in.
    enter(&mut h, child);
    let active = (h.app.router.active().context_id, h.app.active_window);
    let focus = h.app.windows[h.app.active_window].focused_pane;

    assert!(h.app.move_pane_into_child_context(b, child).is_ok());

    assert_eq!(
        (h.app.router.active().context_id, h.app.active_window),
        active
    );
    assert_eq!(h.app.windows[h.app.active_window].focused_pane, focus);
    assert_eq!(strip_panes(&h, child), vec![vec![a], vec![b]]);
    assert_eq!(window_of(&h, parent).panes.len(), 2);
}

#[test]
fn moving_the_focused_pane_refocuses_its_window_and_stays_in_its_context() {
    let mut h = HostHarness::new();
    let ([_a, b, c], parent, child) = parent_with_child(&mut h);
    assert!(h.app.focus_pane_in_strip(b));
    assert_eq!(h.app.active_focused_pane_id(), Some(b));

    assert!(h.app.move_pane_into_child_context(b, child).is_ok());

    assert_eq!(h.app.router.active().context_id, parent);
    assert_eq!(h.app.active_focused_pane_id(), Some(c));
}

#[test]
fn move_refusals_name_the_problem_and_change_nothing() {
    let mut h = HostHarness::new();
    let panes = [
        h.add_test_pane(),
        h.add_test_pane(),
        h.add_test_pane(),
        h.add_test_pane(),
        h.add_test_pane(),
    ];
    let [a, b, c, d, _e] = panes;
    let parent = h.app.router.active().context_id;
    h.app
        .set_context_columns(parent, panes.iter().map(|p| vec![*p]).collect());
    h.run_frames(2);
    // child1 holds a and c, with c wrapped into a grandchild; child2 holds b;
    // the parent keeps d and e.
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[a], a, Some("child1".into())));
    let child1 = h.app.router.active().context_id;
    enter(&mut h, parent);
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[b], b, Some("child2".into())));
    let child2 = h.app.router.active().context_id;
    enter(&mut h, parent);
    assert!(h.app.move_pane_into_child_context(c, child1).is_ok());
    enter(&mut h, child1);
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[c], c, Some("grand".into())));
    let grand = h.app.router.active().context_id;
    enter(&mut h, parent);
    let portal = *window_of(&h, parent)
        .panes
        .iter()
        .find(|(_, p)| p.as_portal().is_some())
        .unwrap()
        .0;
    h.app.conjoined_contexts.insert(child2, d);

    let cases: Vec<(&str, u64, u64, Vec<String>)> = vec![
        (
            "missing pane",
            999_999,
            child1,
            vec!["pane 999999".into(), "not found".into()],
        ),
        (
            "portal",
            portal,
            child1,
            vec![format!("pane {portal}"), "portal".into()],
        ),
        (
            "missing context",
            d,
            999_999,
            vec!["context 999999".into(), "not found".into()],
        ),
        (
            "own context",
            d,
            parent,
            vec![format!("context {parent}"), "direct child".into()],
        ),
        (
            "grandchild",
            d,
            grand,
            vec![format!("context {grand}"), "direct child".into()],
        ),
        (
            "sibling",
            a,
            child2,
            vec![format!("context {child2}"), "direct child".into()],
        ),
        (
            "parent",
            a,
            parent,
            vec![format!("context {parent}"), "direct child".into()],
        ),
        (
            "conjoined parent",
            d,
            child1,
            vec![format!("pane {d}"), "conjoined".into()],
        ),
    ];
    for (name, pane, context, words) in cases {
        let before = snapshot(&h);
        let error = h
            .app
            .move_pane_into_child_context(pane, context)
            .expect_err(name);
        for word in &words {
            assert!(
                error.contains(word.as_str()),
                "{name}: {error:?} lacks {word:?}"
            );
        }
        assert_eq!(snapshot(&h), before, "{name}: a refusal changes nothing");
    }
}

#[test]
fn move_refuses_the_last_pane_of_its_context() {
    let mut h = HostHarness::new();
    let panes = [h.add_test_pane(), h.add_test_pane()];
    let parent = h.app.router.active().context_id;
    h.app
        .set_context_columns(parent, panes.iter().map(|p| vec![*p]).collect());
    h.run_frames(2);
    assert!(h.app.wrap_panes_to_subcontext(&[panes[0]], panes[0], None));
    let child = h.app.router.active().context_id;
    enter(&mut h, parent);
    let before = snapshot(&h);

    let error = h
        .app
        .move_pane_into_child_context(panes[1], child)
        .expect_err("the parent would keep only its portal");

    assert!(error.contains(&format!("pane {}", panes[1])), "{error}");
    assert!(error.contains("last"), "{error}");
    assert_eq!(snapshot(&h), before);
}

#[test]
fn move_removes_a_source_page_it_empties_when_the_context_has_other_pages() {
    let mut h = HostHarness::new();
    let ([_a, b, c], parent, child) = parent_with_child(&mut h);
    // Put b alone on a second page of the parent.
    let source = h
        .app
        .windows
        .iter()
        .position(|w| w.context_id == parent)
        .unwrap();
    let moved = h.app.windows[source].take_pane(b).unwrap();
    let tile = h.app.windows[source].tree.tiles.find_pane(&b).unwrap();
    h.app.windows[source].tree.remove_recursively(tile);
    let mut page = crate::host::context::Window {
        name: String::new(),
        path: std::env::temp_dir(),
        tree: egui_tiles::Tree::empty("second_page"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: h.app.next_window_id,
        context_id: parent,
        tree_history: Default::default(),
    };
    h.app.next_window_id += 1;
    let tile = page.tree.tiles.insert_pane(b);
    page.tree.root = Some(tile);
    page.panes.insert(b, moved).unwrap();
    h.app.windows.push(page);
    let pages = |h: &HostHarness| {
        h.app
            .windows
            .iter()
            .filter(|w| w.context_id == parent)
            .count()
    };
    assert_eq!(pages(&h), 2);

    assert!(h.app.move_pane_into_child_context(b, child).is_ok());

    assert_eq!(pages(&h), 1, "the emptied page is removed as a close does");
    assert!(window_of(&h, parent).panes.contains_key(&c));
}

#[test]
fn moved_pane_survives_save_and_restore_in_the_child() {
    let mut h = HostHarness::new();
    let ([a, b, c], parent, child) = parent_with_child(&mut h);
    assert!(h.app.move_pane_into_child_context(b, child).is_ok());
    assert!(h.app.save_workspace_now(), "a move must stay saveable");
    let profile = h.profile_dir().to_path_buf();
    crate::workspace::WorkspaceFile::load_from(&profile).expect("the saved workspace validates");

    let restored = HostHarness::from_profile_dir(profile);

    assert_eq!(strip_panes(&restored, child), vec![vec![a], vec![b]]);
    let page = window_of(&restored, parent);
    assert!(page.panes.contains_key(&c) && !page.panes.contains_key(&b));
    assert_eq!(page.panes.len(), 2, "the parent holds {c} and the portal");
    assert_eq!(
        page.panes
            .values()
            .filter(|p| p.as_portal().is_some())
            .count(),
        1
    );
}

#[test]
fn moved_terminal_authority_reports_the_child_context_and_root() {
    let mut h = HostHarness::new();
    let a = h.add_focused_terminal();
    let b = h.add_focused_terminal();
    let _c = h.add_focused_terminal();
    let parent = h.app.router.active().context_id;
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[a], a, Some("child".into())));
    let child = h.app.router.active().context_id;
    enter(&mut h, parent);
    let child_root = std::env::temp_dir().canonicalize().unwrap();
    let idx = h.app.router.position(|c| c.context_id == child).unwrap();
    h.app.router.get_mut(idx).root = child_root.clone();
    let scope = |h: &HostHarness| {
        h.app
            .terminal_incarnation(b)
            .and_then(|t| t.authority())
            .expect("terminal with a grant")
            .scope()
    };
    assert_eq!(scope(&h).context_id, parent);

    assert!(h.app.move_pane_into_child_context(b, child).is_ok());

    let moved = scope(&h);
    assert_eq!(moved.context_id, child);
    assert_eq!(moved.workspace_root, child_root);
}

#[test]
fn move_request_replies_with_the_destination_or_the_reason() {
    let mut h = HostHarness::new();
    let ([_a, b, _c], _parent, child) = parent_with_child(&mut h);
    let reply = ipc_json_reply(&mut h, |rf| {
        plexi_protocol::HostRequest::MovePaneIntoContext {
            pane_id: 999_999,
            context_id: child,
            response_file: Some(rf),
        }
    });
    assert!(
        reply["error"].as_str().unwrap().contains("pane 999999"),
        "{reply}"
    );
    assert!(reply.get("ok").is_none());

    let reply = ipc_json_reply(&mut h, |rf| {
        plexi_protocol::HostRequest::MovePaneIntoContext {
            pane_id: b,
            context_id: child,
            response_file: Some(rf),
        }
    });
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["pane_id"], b);
    assert_eq!(reply["context_id"], child);
    assert_eq!(reply["context"], "child");
}

#[test]
fn move_refuses_a_destination_that_already_holds_the_id_before_changing_anything() {
    let mut h = HostHarness::new();
    let ([_a, b, _c], _parent, child) = parent_with_child(&mut h);
    let squatter = h.add_test_pane();
    let idx = h
        .app
        .windows
        .iter()
        .position(|w| w.panes.contains_key(&squatter))
        .unwrap();
    let pane = h.app.windows[idx].take_pane(squatter).unwrap();
    let dest = h
        .app
        .windows
        .iter()
        .position(|w| w.context_id == child)
        .unwrap();
    h.app.windows[dest].panes.insert(b, pane).unwrap();
    let before = snapshot(&h);

    let error = h
        .app
        .move_pane_into_child_context(b, child)
        .expect_err("occupied");

    assert!(error.contains("already taken"), "{error}");
    assert_eq!(snapshot(&h), before, "the source is untouched");
}

#[test]
fn moving_the_focused_pane_reveals_the_successor_column_in_the_source_strip() {
    let mut h = HostHarness::new();
    let panes: Vec<u64> = (0..6).map(|_| h.add_test_pane()).collect();
    let parent = h.app.router.active().context_id;
    h.app
        .set_context_columns(parent, panes.iter().map(|p| vec![*p]).collect());
    h.run_frames(2);
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[panes[0]], panes[0], Some("child".into())));
    let child = h.app.router.active().context_id;
    enter(&mut h, parent);
    let (last, successor) = (panes[5], panes[4]);
    assert!(h.app.focus_pane_in_strip(last));
    h.app.host.strip_mut(parent).unwrap().scroll_offset_px = 0.0;

    assert!(h.app.move_pane_into_child_context(last, child).is_ok());

    let strip = h.app.host.strip(parent).expect("the source strip is kept");
    assert_eq!(strip.focused_pane, Some(successor));
    assert!(
        strip.scroll_offset_px > 0.0,
        "the successor's column was scrolled into view"
    );
}

#[test]
fn move_clears_zoom_on_the_destination_page() {
    let mut h = HostHarness::new();
    let ([a, b, _c], _parent, child) = parent_with_child(&mut h);
    let dest = h
        .app
        .windows
        .iter()
        .position(|w| w.context_id == child)
        .unwrap();
    let tile = h.app.windows[dest].tree.tiles.find_pane(&a).unwrap();
    h.app.windows[dest].zoom_to(tile);
    assert!(h.app.windows[dest].zoomed_pane.is_some());

    assert!(h.app.move_pane_into_child_context(b, child).is_ok());

    assert_eq!(h.app.windows[dest].zoomed_pane, None);
    assert!(h.app.windows[dest].tree.tiles.find_pane(&b).is_some());
}

#[test]
fn move_retires_the_movers_pending_approval_and_leaves_other_panes_alone() {
    use crate::broker::gate::{Admission, AdmitRequest, NeedsYouResolution, PermissionMonitor};
    use crate::broker::{ActorScope, TargetType};
    let mut h = HostHarness::new();
    let a = h.add_focused_terminal();
    let b = h.add_focused_terminal();
    let c = h.add_focused_terminal();
    let _d = h.add_focused_terminal();
    let parent = h.app.router.active().context_id;
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[a], a, Some("child".into())));
    let child = h.app.router.active().context_id;
    enter(&mut h, parent);
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let workspace = h.workspace_root();
    let ask = |h: &HostHarness, pane: u64, call: &str| {
        let principal =
            crate::broker::principal::Principal::Pane(h.app.pane_principal(pane).unwrap());
        match monitor.admit(AdmitRequest {
            call_id: call,
            tool: "pane.send",
            input_json: &format!(r#"{{"pane_id":42,"operation_id":"{call}"}}"#),
            principal: &principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: &workspace,
            context_id: parent,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::Capability,
        }) {
            Admission::Required { pending_request_id } => pending_request_id,
            _ => panic!("expected approval"),
        }
    };
    let moved_ask = ask(&h, b, "move-b");
    let other_ask = ask(&h, c, "move-c");

    assert!(h.app.move_pane_into_child_context(b, child).is_ok());

    let resolution = |id: &str| monitor.host_records().question(id).unwrap().resolution;
    assert_eq!(resolution(&moved_ask), Some(NeedsYouResolution::Retired));
    assert_eq!(resolution(&other_ask), None);
}

#[test]
fn move_into_a_tabs_root_appends_a_column_beside_the_tabs() {
    let mut h = HostHarness::new();
    let ([a, b, _c], _parent, child) = parent_with_child(&mut h);
    let dest = h
        .app
        .windows
        .iter()
        .position(|w| w.context_id == child)
        .unwrap();
    let tile = h.app.windows[dest].tree.tiles.find_pane(&a).unwrap();
    let tabs = h.app.windows[dest].tree.tiles.insert_tab_tile(vec![tile]);
    h.app.windows[dest].tree.root = Some(tabs);

    assert!(h.app.move_pane_into_child_context(b, child).is_ok());

    assert_eq!(strip_panes(&h, child), vec![vec![a], vec![b]]);
    let tree = &h.app.windows[dest].tree;
    let Some(egui_tiles::Tile::Container(egui_tiles::Container::Linear(root))) =
        tree.root.and_then(|r| tree.tiles.get(r))
    else {
        panic!("the new root is a linear split")
    };
    assert_eq!(root.dir, egui_tiles::LinearDir::Horizontal);
    assert_eq!(root.children.len(), 2);
    let last = tree.tiles.find_pane(&b).unwrap();
    assert_eq!(
        h.app.windows[dest].find_first_pane_in(root.children[1]),
        Some(last)
    );
}

#[test]
fn move_lands_on_the_first_page_with_a_layout_when_the_remembered_page_is_empty() {
    let mut h = HostHarness::new();
    let ([a, b, _c], _parent, child) = parent_with_child(&mut h);
    let populated = window_of(&h, child).window_id;
    let empty = crate::host::context::Window {
        name: String::new(),
        path: std::env::temp_dir(),
        tree: egui_tiles::Tree::empty("empty_page"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: h.app.next_window_id,
        context_id: child,
        tree_history: Default::default(),
    };
    h.app.context_active_window.insert(child, empty.window_id);
    h.app.next_window_id += 1;
    h.app.windows.push(empty);

    assert!(h.app.move_pane_into_child_context(b, child).is_ok());

    let landed = h
        .app
        .windows
        .iter()
        .find(|w| w.panes.contains_key(&b))
        .unwrap();
    assert_eq!(landed.window_id, populated);
    assert!(landed.panes.contains_key(&a));
}
