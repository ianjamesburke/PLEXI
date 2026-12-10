use super::*;

/// The `ref` `plexi pane state` reports for the node with this role and label.
fn node_ref_of(h: &HostHarness, pane_id: PaneId, role: &str, label: &str) -> String {
    pane_semantics(h, pane_id)
        .nodes
        .into_iter()
        .find(|n| n.role == role && n.label.as_deref() == Some(label))
        .and_then(|n| n.r#ref)
        .unwrap_or_else(|| panic!("pane state has no {role} {label:?} with a ref"))
}

/// Dispatch `ClickPaneNode` through the host's IPC arm and read its answer.
/// No frame runs: the answer must already be written when dispatch returns.
fn activate_now(h: &mut HostHarness, pane_id: PaneId, node_ref: &str) -> serde_json::Value {
    let response_file = crate::testing::reply::expect("activate");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::ClickPaneNode {
            pane_id,
            node_ref: node_ref.to_string(),
            response_file: Some(response_file.clone()),
        },
    );
    crate::testing::reply::json(&response_file)
}

/// Service the pane only through `ViewRuntime::background_tick` (the
/// `App::logic` path a hidden window gets) until `done` holds.
fn tick_view_until(
    h: &mut HostHarness,
    pane_id: PaneId,
    what: &str,
    done: impl Fn(&crate::host::pane::SemanticPaneState) -> bool,
) {
    let start = std::time::Instant::now();
    loop {
        let view = h
            .app
            .windows
            .iter_mut()
            .find_map(|win| win.panes.get_mut(&pane_id))
            .and_then(Pane::as_view_mut)
            .expect("view pane");
        view.runtime.background_tick();
        if done(&view.semantic_state()) {
            return;
        }
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "timed out waiting for {what}: {:?}",
            view.semantic_state()
                .nodes
                .iter()
                .filter_map(|n| n.label.clone())
                .collect::<Vec<_>>()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn has_label(state: &crate::host::pane::SemanticPaneState, label: &str) -> bool {
    state
        .nodes
        .iter()
        .any(|n| n.label.as_deref() == Some(label))
}

/// Swap the probe's "Approve A" for "Delete B" through a host key event.
fn swap_approve_for_delete(h: &mut HostHarness, pane_id: PaneId) {
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "s".to_string(),
        response_file: None,
    });
    let start = std::time::Instant::now();
    while !has_label(&pane_semantics(h, pane_id), "Delete B") {
        h.run_frames(1);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "the probe never swapped Approve A for Delete B"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Stint 1600: a node ref read from pane state activates exactly the control
/// that was read. Drives the REAL `plugins/dev/node-click-probe` Python pane
/// through the production `HostRequest::ClickPaneNode` arm: the answer is
/// written before any frame runs, refusals are named errors, and the guest's
/// re-rendered view reflects the delivered action.
#[test]
fn click_pane_node_activates_button_and_mutates_guest_view() {
    let mut h = HostHarness::new();
    let pane_id = h.launch_dev_view("node-click-probe");

    let state = pane_semantics(&h, pane_id);
    assert_eq!(
        state.schema_version,
        crate::host::pane::SEMANTIC_PANE_STATE_SCHEMA_VERSION
    );
    let count = state
        .nodes
        .iter()
        .find(|n| n.role == "text")
        .expect("count");
    assert_eq!(count.label.as_deref(), Some("0"), "count starts at 0");

    // A bare node id is not a ref.
    let bare = activate_now(&mut h, pane_id, &count.id);
    assert!(
        bare["error"]
            .as_str()
            .unwrap_or_default()
            .contains("malformed node ref"),
        "{bare:?}"
    );
    // A ref to a non-interactive node is refused by name.
    let text_ref = count.r#ref.clone().expect("text node ref");
    let text = activate_now(&mut h, pane_id, &text_ref);
    assert!(
        text["error"]
            .as_str()
            .unwrap_or_default()
            .contains("not interactive"),
        "{text:?}"
    );

    // The answer is written with no frame run, and the guest already holds
    // the action: servicing it through the logic path alone shows the result.
    let increment = node_ref_of(&h, pane_id, "button", "Increment");
    assert_eq!(
        activate_now(&mut h, pane_id, &increment),
        serde_json::json!({"ok": true})
    );
    tick_view_until(&mut h, pane_id, "count 1", |state| has_label(state, "1"));
}

/// Stint 1600, the stale-ref refusal: a ref read while the probe showed
/// "Approve A" is refused once "Delete B" replaced it at the same place, the
/// error names what the node is now, and the guest receives no action.
#[test]
fn stale_node_ref_is_refused_and_delivers_nothing() {
    let mut h = HostHarness::new();
    let pane_id = h.launch_dev_view("node-click-probe");

    let approve = node_ref_of(&h, pane_id, "button", "Approve A");
    swap_approve_for_delete(&mut h, pane_id);

    let refused = activate_now(&mut h, pane_id, &approve);
    let error = refused["error"].as_str().unwrap_or_default();
    assert!(error.contains("stale"), "{refused:?}");
    assert!(error.contains("button \"Delete B\""), "{refused:?}");

    // Nothing reached the guest: give any stray action time to land.
    let settle = std::time::Instant::now();
    while settle.elapsed() < std::time::Duration::from_millis(750) {
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        has_label(&pane_semantics(&h, pane_id), "approved:0 deleted:0"),
        "a refused ref must deliver no action"
    );

    // Not vacuous: the fresh ref for the control now shown does deliver.
    let delete = node_ref_of(&h, pane_id, "button", "Delete B");
    assert_eq!(
        activate_now(&mut h, pane_id, &delete),
        serde_json::json!({"ok": true})
    );
    wait_for_text_label(&mut h, pane_id, "approved:", "approved:0 deleted:1");
}

/// Stint 1600: unkeyed siblings are part of a control's meaning. When the
/// probe's tree changes around a button (a sibling is replaced, the count
/// text changes), every ref read before the change is refused.
#[test]
fn node_ref_goes_stale_when_a_sibling_changes() {
    let mut h = HostHarness::new();
    let pane_id = h.launch_dev_view("node-click-probe");

    let increment_before = node_ref_of(&h, pane_id, "button", "Increment");
    swap_approve_for_delete(&mut h, pane_id);
    let refused = activate_now(&mut h, pane_id, &increment_before);
    let error = refused["error"].as_str().unwrap_or_default();
    assert!(error.contains("stale"), "{refused:?}");
    assert!(error.contains("button \"Increment\""), "{refused:?}");
}

/// Stint 1600: activation is delivered from the IPC arm, never at paint, so a
/// pane that is not painted (hidden window, inactive context) still gets it.
/// No frame runs in this test after the pane's first render: the answer and
/// the guest's reaction are both observed through the logic path alone.
#[test]
fn node_activation_reaches_a_pane_that_is_not_painted() {
    let mut h = HostHarness::new();
    let pane_id = h.launch_dev_view("node-click-probe");

    let approve = node_ref_of(&h, pane_id, "button", "Approve A");
    assert_eq!(
        activate_now(&mut h, pane_id, &approve),
        serde_json::json!({"ok": true})
    );
    tick_view_until(&mut h, pane_id, "approved:1", |state| {
        has_label(state, "approved:1 deleted:0")
    });
}

/// Stint 1600: a hot reload drops the committed tree and renews the pane's
/// epoch. A click while the tree is gone is an immediate error, never a
/// click carried to whatever renders next; a ref read before the reload is
/// stale after it, and a ref read after it works.
#[test]
fn node_activation_during_hot_reload_is_refused_and_old_refs_go_stale() {
    let mut h = HostHarness::new();
    let pane_id = h.launch_dev_view("node-click-probe");

    let before = node_ref_of(&h, pane_id, "button", "Increment");
    assert!(
        h.app
            .reload_view_pane(pane_id, "test: activation during reload"),
        "reload_view_pane must relaunch the Python pane"
    );
    let during = activate_now(&mut h, pane_id, &before);
    assert!(
        during["error"]
            .as_str()
            .unwrap_or_default()
            .contains("waiting for its first reloaded view"),
        "{during:?}"
    );

    // The last good tree stays painted while the new guest boots, so a
    // visible label no longer shows the reload finished: wait until the pane
    // stops refusing activation as waiting for its first reloaded view.
    let start = std::time::Instant::now();
    while activate_now(&mut h, pane_id, &before)["error"]
        .as_str()
        .unwrap_or_default()
        .contains("waiting for its first reloaded view")
    {
        h.run_frames(1);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "the relaunched pane never rendered"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let after = activate_now(&mut h, pane_id, &before);
    assert!(
        after["error"]
            .as_str()
            .unwrap_or_default()
            .contains("stale"),
        "{after:?}"
    );
    let fresh = node_ref_of(&h, pane_id, "button", "Increment");
    assert_ne!(fresh, before);
    assert_eq!(
        activate_now(&mut h, pane_id, &fresh),
        serde_json::json!({"ok": true})
    );
    wait_for_text_label(&mut h, pane_id, "1", "1");
}

/// Stint 1600: builtin views have no node refs. `--node` on one is refused
/// with the builtin text, and a tester drives the File Explorer by position:
/// the View menu button and then the "Show hidden files" checkbox, each at
/// the center of the bounds its pane state reports, made pane-relative.
#[test]
fn builtin_pane_refuses_node_refs_and_takes_position_clicks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(crate::file_browser::FileBrowserView::new(
            tmp.path().to_path_buf(),
        )),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    h.run_frames(2);

    let refused = activate_now(&mut h, pane_id, "5.0123456789abcdef");
    assert_eq!(
        refused["error"].as_str(),
        Some(format!(
            "pane {pane_id} is a builtin view and has no node refs; click by position with pane click <x> <y>"
        ))
        .as_deref()
    );
    assert!(
        pane_semantics(&h, pane_id)
            .nodes
            .iter()
            .all(|n| n.r#ref.is_none()),
        "builtin nodes carry no ref"
    );

    let read_show_hidden = |h: &mut HostHarness| -> bool {
        let win = h.app.active_window;
        let pane = h.app.windows[win].panes.get_mut(&pane_id).expect("pane");
        let ViewRuntime::Builtin(app) = &mut pane.as_view_mut().expect("view pane").runtime else {
            panic!("pane {pane_id} is not a builtin plugin");
        };
        app.as_any_mut()
            .downcast_mut::<crate::file_browser::FileBrowserView>()
            .expect("pane is a FileBrowserView")
            .show_hidden()
    };
    // AccessKit bounds are a by-product of a paint pass, and a popup's first
    // pass is an invisible sizing pass placed elsewhere: read bounds once
    // they hold still across a frame, as a tester re-reading pane state does.
    let settled_bounds = |h: &mut HostHarness, role: &str, label: &str| -> [f64; 4] {
        let read = |h: &HostHarness| {
            pane_semantics(h, pane_id)
                .nodes
                .into_iter()
                .find(|n| n.role == role && n.label.as_deref() == Some(label))
                .and_then(|n| n.bounds)
        };
        for _ in 0..20 {
            let before = read(h);
            h.run_frames(1);
            if let (Some(before), Some(after)) = (before, read(h)) {
                if before == after {
                    return after;
                }
            }
        }
        panic!("pane state never settled on a {role} {label:?} with bounds");
    };
    let click_at_bounds = |h: &mut HostHarness, role: &str, label: &str| {
        let bounds = settled_bounds(h, role, label);
        let (win, tile) = h.app.find_pane_in_any_window(pane_id).expect("pane tile");
        let origin = h.app.windows[win]
            .tree
            .tiles
            .rect(tile)
            .expect("pane rect")
            .min;
        let x = ((bounds[0] + bounds[2]) / 2.0) as f32 - origin.x;
        let y = ((bounds[1] + bounds[3]) / 2.0) as f32 - origin.y;
        let response = crate::testing::reply::expect("position-click");
        h.inject_click(pane_id, x, y, "left", Some(response.clone()));
        h.run_frames(2);
        assert_eq!(crate::testing::reply::json(&response)["ok"], true);
    };

    assert!(!read_show_hidden(&mut h), "show_hidden must start disabled");
    click_at_bounds(&mut h, "button", "View \u{2304}");
    click_at_bounds(&mut h, "checkbox", "Show hidden files");
    assert!(
        read_show_hidden(&mut h),
        "a position click on the checkbox toggles it"
    );
}

/// Stint 0426: `plexi pane key` / `HostRequest::KeyPane` targeting a real
/// WASM Python pane (`plugins/dev/key-event-probe`, a keyboard-only counter —
/// no click/pointer input). Drives a real subprocess through the exact
/// dispatch `KeyPane` uses (`drive_native_pane_key` → `ViewRuntime::handle_key`
/// → `LivePythonPane::handle_key`) and asserts the guest's re-rendered state
/// actually changed — not just that the command returned `{"ok": true}`.
/// Written first per TESTING.md/TDD to confirm this path was broken before
/// any fix, mirroring `click_pane_node_activates_button_and_mutates_guest_view`.
#[test]
fn key_pane_delivers_key_event_and_mutates_guest_view() {
    let mut h = HostHarness::new();

    let pane_id = h.launch_dev_view("key-event-probe");

    let initial_count = h.app.windows[h.app.active_window]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .map(|pane| pane.semantic_state())
        .and_then(|state| {
            state
                .nodes
                .iter()
                .find(|n| n.role == "text")
                .and_then(|n| n.label.clone())
        });
    assert_eq!(initial_count.as_deref(), Some("0"), "count starts at 0");

    let key_response = crate::testing::reply::expect("key-pane-plus");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "plus".to_string(),
        response_file: Some(key_response.clone()),
    });
    h.run_frames(1);
    let response = crate::testing::reply::json(&key_response);
    assert_eq!(response["ok"], true, "key dispatch failed: {response:?}");

    let start = std::time::Instant::now();
    let mut observed_count: Option<String> = None;
    loop {
        h.run_frames(1);
        let state = h.app.windows[h.app.active_window]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .map(|pane| pane.semantic_state());
        if let Some(state) = &state {
            observed_count = state
                .nodes
                .iter()
                .find(|n| n.role == "text")
                .and_then(|n| n.label.clone());
        }
        if observed_count.as_deref() == Some("1") {
            break;
        }
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "plugin did not reflect the key event's mutation in time (last seen: {observed_count:?})"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Stint 0430: bare Escape on a focused WASM/Python pane must close it. The
/// Escape→CloseView binding (keys.rs, `BindingContext::ViewActive`) fires in
/// `poll_actions` only when the focused plugin's `handle_key` did NOT consume the
/// key. `LivePythonPane::handle_key` used to report `Consumed` for bare Escape
/// (`python_key_events` forwarded it), which claimed Escape out of the frame's
/// input buffer before `poll_actions` ran — so the pane never closed. Drive a
/// real subprocess pane and a genuine Escape `RawInput` through a live frame
/// and assert the pane closes.
#[test]
fn bare_escape_closes_focused_python_wasm_pane() {
    let mut h = HostHarness::new();

    let pane_id = h.launch_dev_view("key-event-probe");
    h.focus_pane(pane_id);
    h.run_frames(1);
    assert!(
        h.state().open_panes.contains(&pane_id),
        "pane must be open and focused before the Escape press"
    );

    // Drive a genuine bare Escape through a real frame's RawInput. The focused
    // Python pane's handle_key returns Passthrough for it, so poll_actions fires
    // CloseView within this same frame.
    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events: vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    });

    assert!(
        !h.state().open_panes.contains(&pane_id),
        "bare Escape on a focused Python-WASM pane must close it (Escape→CloseView)"
    );
}
