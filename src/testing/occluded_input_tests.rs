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
