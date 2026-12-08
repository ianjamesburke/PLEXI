//! Stints 2141 and 1573: input an agent injects reaches a host whose window
//! is hidden (occluded by another app, or minimized). eframe skips `ui` on a
//! hidden pass unless the app holds injected input, so every pass here is a
//! `hidden_frame`: a widget-driven surface must still take the input.

use super::*;
use crate::broker::caller::RequestOrigin;
use crate::host::pane::ViewRuntime;

const MAX_PASSES: u32 = 8;

fn hidden_frames_until(
    h: &mut HostHarness,
    mut done: impl FnMut(&mut HostHarness) -> bool,
) -> bool {
    for _ in 0..MAX_PASSES {
        h.hidden_frame();
        if done(h) {
            return true;
        }
    }
    false
}

fn editor_pane(h: &HostHarness) -> PaneId {
    h.app
        .windows
        .iter()
        .flat_map(|w| w.panes.iter())
        .find_map(|(id, pane)| match &pane.as_view()?.runtime {
            ViewRuntime::Builtin(app) if app.type_id() == "text-editor" => Some(*id),
            _ => None,
        })
        .expect("a text editor pane is open")
}

#[test]
fn an_occluded_text_editor_takes_pane_send_and_pane_key() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("note.md");
    std::fs::write(&file, "").unwrap();
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new(file)),
        crate::app::permissions::PluginPermissions::builtin(),
        dir.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = editor_pane(&h);
    h.run_hidden_frames(2);

    h.app.handle_pane_ipc_request(
        RequestOrigin::HostSystem,
        HostRequest::SendToPane {
            generated_operation_id: false,
            paste: false,
            pane_id,
            text: "agent typed".to_string(),
            submit: false,
            response_file: None,
            operation_id: None,
        },
    );
    assert!(
        hidden_frames_until(&mut h, |h| h.text_editor_mut(pane_id).composed_for_test()
            == "agent typed"),
        "pane send to an occluded editor left source {:?}",
        h.text_editor_mut(pane_id).composed_for_test()
    );

    h.app.handle_pane_ipc_request(
        RequestOrigin::HostSystem,
        HostRequest::KeyPane {
            pane_id,
            key: "h".to_string(),
            response_file: None,
        },
    );
    assert!(
        hidden_frames_until(&mut h, |h| h.text_editor_mut(pane_id).composed_for_test()
            == "agent typedh"),
        "pane key to an occluded editor left source {:?}",
        h.text_editor_mut(pane_id).composed_for_test()
    );
    assert!(
        !eframe::App::wants_hidden_ui_pass(&h.app),
        "with the queue drained, hidden passes are logic-only again"
    );
}

#[test]
fn an_occluded_host_runs_host_key_scratchpad() {
    let mut h = HostHarness::new();
    let origin = h.add_test_pane();
    h.focus_pane(origin);
    h.run_hidden_frames(2);
    let before = h.app.windows[h.app.active_window].panes.len();

    h.app.handle_pane_ipc_request(
        RequestOrigin::HostSystem,
        HostRequest::HostKey {
            key: "cmd+shift+space".to_string(),
            response_file: String::new(),
        },
    );
    assert!(
        hidden_frames_until(&mut h, |h| h.app.windows[h.app.active_window].panes.len()
            > before),
        "host key cmd+shift+space on an occluded host opened no scratchpad"
    );
}

fn host_key(h: &mut HostHarness, key: &str) -> String {
    let token = crate::testing::reply::expect(&format!("host-key-{key}"));
    h.app.handle_pane_ipc_request(
        RequestOrigin::HostSystem,
        HostRequest::HostKey {
            key: key.to_string(),
            response_file: token.clone(),
        },
    );
    token
}

/// Two test panes side by side, the second focused.
fn split_pair(h: &mut HostHarness) -> (PaneId, PaneId) {
    let first = h.add_test_pane();
    let second = h.add_test_pane();
    let win = &mut h.app.windows[0];
    let tiles = [first, second].map(|pane| win.tree.tiles.find_pane(&pane).expect("tile"));
    win.tree.root = Some(win.tree.tiles.insert_horizontal_tile(tiles.to_vec()));
    h.focus_pane(second);
    h.run_hidden_frames(2);
    (first, second)
}

fn two_panes_asking_to_close() -> HostHarness {
    let mut h = HostHarness::new();
    h.app.config.confirm_close = Some(true);
    split_pair(&mut h);
    h
}

#[test]
fn an_occluded_host_opens_and_cancels_close_confirm_by_host_key_in_order() {
    let mut h = two_panes_asking_to_close();
    let panes = h.app.windows[h.app.active_window].panes.len();

    // Two requests queued before any pass: each takes its own pass, in order,
    // so Esc reaches the dialog cmd+w opened rather than the pass before it.
    let close = host_key(&mut h, "cmd+w");
    let cancel = host_key(&mut h, "escape");
    assert!(
        !crate::testing::reply::answered(&close),
        "host key replied before any UI pass took it"
    );
    h.hidden_frame();
    assert!(h.app.pane_close_dialog.is_some(), "cmd+w asked nothing");
    assert_eq!(
        crate::testing::reply::json(&close),
        serde_json::json!({"ok": true})
    );
    assert!(
        !crate::testing::reply::answered(&cancel),
        "Esc shared cmd+w's pass"
    );
    assert!(hidden_frames_until(&mut h, |h| h
        .app
        .pane_close_dialog
        .is_none()));
    assert_eq!(
        crate::testing::reply::json(&cancel),
        serde_json::json!({"ok": true})
    );
    assert_eq!(h.app.windows[h.app.active_window].panes.len(), panes);
}

#[test]
fn an_expired_host_key_replies_an_error_and_never_runs_on_a_later_pass() {
    let mut h = two_panes_asking_to_close();
    let panes = h.app.windows[h.app.active_window].panes.len();
    let stale = host_key(&mut h, "cmd+shift+space");
    let fresh = host_key(&mut h, "cmd+w");
    // No pass ran before the first request's deadline.
    h.app.pending_host_keys[0].expires_at = std::time::Instant::now();

    h.run_hidden_frames(3);
    let error = crate::testing::reply::json(&stale)["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(error.contains("not delivered"), "stale reply: {error:?}");
    assert_eq!(
        h.app.windows[h.app.active_window].panes.len(),
        panes,
        "the expired cmd+shift+space ran late and opened a scratchpad"
    );
    assert!(
        h.app.pane_close_dialog.is_some(),
        "the live key after it did not run"
    );
    assert_eq!(
        crate::testing::reply::json(&fresh),
        serde_json::json!({"ok": true})
    );
}

#[test]
fn queued_input_for_a_closed_pane_stops_forcing_hidden_ui_passes() {
    let mut h = HostHarness::new();
    let (keep, gone) = split_pair(&mut h);
    h.app
        .pending_pane_inputs
        .entry(gone)
        .or_default()
        .push(Default::default());
    h.app.pending_pane_clicks.insert(
        gone,
        crate::host::pane::PendingPaneClick {
            pos: egui::Pos2::ZERO,
            button: "left",
            phase: crate::host::pane::PointerPhase::Click,
        },
    );
    h.app.close_pane_by_id(gone);
    assert!(h.app.find_pane_in_any_window(keep).is_some());
    h.run_hidden_frames(2);
    assert!(
        !eframe::App::wants_hidden_ui_pass(&h.app),
        "input queued for a closed pane keeps a hidden host running UI passes"
    );
}
