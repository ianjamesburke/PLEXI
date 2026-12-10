use super::*;

/// Stint 2149: every close of a Python view logs exactly one `view_closed`
/// with the catalog id, runtime kind and pane id, whatever its placement.
/// Split and tab closes run `close_tile`; overlay closes run
/// `restore_overlay_replacement`. Neither may log it twice.
#[test]
fn closing_a_view_logs_one_view_closed_for_every_placement() {
    for layout in ["split_h", "tab", "overlay"] {
        for modifiers in [egui::Modifiers::NONE, egui::Modifiers::COMMAND] {
            let key = if modifiers.command {
                egui::Key::W
            } else {
                egui::Key::Escape
            };
            let mut h = HostHarness::new();
            let term = h.add_focused_terminal();
            let workspace = h.workspace_root();
            let opened = crate::testing::open_bundled_view_with_layout(
                &mut h.app,
                "balls",
                Some(layout),
                &[],
                workspace,
            );
            // An overlay reuses the covered pane's id, so the helper sees no new pane.
            let view = if layout == "overlay" {
                term
            } else {
                opened.unwrap()
            };
            let type_id = h.app.windows[0]
                .panes
                .get(&view)
                .and_then(Pane::as_view)
                .filter(|pane| {
                    pane.manifest_id == "balls"
                        && pane.overlay_replaced.is_some() == (layout == "overlay")
                })
                .map(|pane| pane.runtime.type_id().to_string())
                .unwrap_or_else(|| {
                    panic!("{layout}: Balls is not placed as {layout} on pane {view}")
                });
            h.wait_for_first_render(view);
            crate::host::event_log::test_capture_events();
            h.press_key(key, modifiers);
            h.run_frames(3);
            let closed: Vec<_> = crate::host::event_log::test_take_events()
                .into_iter()
                .filter_map(|event| match event {
                    crate::host::event_log::HostEvent::ViewClosed {
                        plugin_id,
                        type_id,
                        pane_id,
                        ..
                    } => Some((plugin_id, type_id, pane_id)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                closed,
                vec![("balls".to_string(), type_id, view)],
                "{layout} closed by {key:?}: expected exactly one view_closed"
            );
        }
    }
}

/// Stint 0549: a continuous-cadence plugin's decoder must let ready frames ride
/// the repaint the frame scheduler already scheduled, instead of forcing a
/// second full-host repaint per guest frame. Drives the bundled Balls
/// plugin and asserts that the suppression path engages end to end.
#[test]
fn continuous_plugin_frames_ride_the_scheduled_repaint() {
    let mut h = HostHarness::new();
    let workspace = h.workspace_root();
    let pane_id = crate::testing::open_bundled_view(&mut h.app, "balls", &[], workspace).unwrap();

    let suppressed = |h: &HostHarness| {
        h.app.windows[h.app.active_window]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .and_then(|pane| match &pane.runtime {
                ViewRuntime::Python(p) => Some(p.suppressed_wakes()),
                _ => None,
            })
            .expect("balls runs on the Python runtime")
    };

    let start = std::time::Instant::now();
    loop {
        h.run_frames(1);
        if suppressed(&h) > 0 {
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "a continuous plugin produced no frame that could ride an already-scheduled repaint"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Stint 0549, the other direction: an input-driven (scheduled-mode) plugin must
/// never have its frame-arrival wake suppressed. Its frames are the response
/// to input, nothing else is scheduled to present them, and the latency would
/// be perceptible. `plugins/dev/key-event-probe` never sets a scheduler mode.
#[test]
fn scheduled_mode_view_never_suppresses_its_frame_wake() {
    let mut h = HostHarness::new();
    let pane_id = h.launch_dev_view("key-event-probe");

    let suppressed = |h: &HostHarness| {
        h.app.windows[h.app.active_window]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .and_then(|pane| match &pane.runtime {
                ViewRuntime::Python(p) => Some(p.suppressed_wakes()),
                _ => None,
            })
            .expect("key-event-probe runs on the Python runtime")
    };

    // Drive real input and let the response frame land.
    let key_response = crate::testing::reply::expect("wake-probe-plus");
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "plus".to_string(),
        response_file: Some(key_response.clone()),
    });
    let start = std::time::Instant::now();
    loop {
        h.run_frames(1);
        let state = h.app.windows[h.app.active_window]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .map(|pane| pane.semantic_state());
        let count = state.as_ref().and_then(|state| {
            state
                .nodes
                .iter()
                .find(|n| n.role == "text")
                .and_then(|n| n.label.clone())
        });
        if count.as_deref() == Some("1") {
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "key-event-probe did not reflect the key event in time"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    assert_eq!(
        suppressed(&h),
        0,
        "an input-driven plugin must never trade presentation latency for saved paints"
    );
}

/// Smoke test for stint 0716's `UiPhase` instrumentation: both visible and
/// hidden-window frame passes must run every `logic` drain without panicking.
/// A visible pass continues on into `ui`/present phases past `logic_complete`,
/// but the hidden path is the one that matters here: `App::ui` never runs
/// while the window is occluded (see the eframe-hidden-window trap in
/// `CLAUDE.md`), so a hidden pass must still reach `logic_complete` — proof
/// every external-client drain in `App::logic` ran to the end without a panic.
#[test]
fn logic_drains_run_without_panic_visible_and_hidden() {
    let mut h = HostHarness::new();
    let _term = h.add_focused_terminal();

    h.run_frames(2);

    h.run_hidden_frames(2);
    assert_eq!(
        crate::platform::logging::current_ui_phase_name(&h.app.ui_phase),
        "logic_complete",
        "hidden frame pass must still run every logic drain and end at logic_complete"
    );
}

#[test]
fn test_host_removes_owned_scratch_on_drop() {
    let h = HostHarness::new();
    let workspace = h.app.windows[0].path.clone();
    let permissions = h.app.permission_store_dir.clone();
    assert!(workspace.is_dir());
    assert!(permissions.is_dir());
    drop(h);
    assert!(
        !workspace.exists(),
        "test workspace leaked: {}",
        workspace.display()
    );
    assert!(
        !permissions.exists(),
        "test permissions leaked: {}",
        permissions.display()
    );
}
