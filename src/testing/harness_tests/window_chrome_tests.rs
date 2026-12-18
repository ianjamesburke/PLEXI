use super::*;

// -- Stint 1180: per-pane focus and visibility events for Python plugins -------

/// Write a CPython-in-WASM plugin that appends every focus/visibility event it
/// receives to its title (`log:shown,gained,...`), so the host-side title is a
/// complete, ordered record of what the guest was told.
fn write_presence_probe(dir: &std::path::Path, plugin_id: &str) {
    std::fs::write(
        dir.join("manifest.toml"),
        format!(
            "schema_version = 2\n\n[plugin]\nid = \"{plugin_id}\"\nname = \"Presence Probe\"\nversion = \"0.1.0\"\ndescription = \"stint 1180 HostHarness fixture\"\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"{plugin_id}.main\"\ndefault = true\n"
        ),
    )
    .expect("write manifest.toml");
    std::fs::write(
        dir.join("main.py"),
        "from plexi_sdk.effects import SetTitle\n\
         from plexi_sdk.events import FocusGained, FocusLost, PaneHidden, PaneShown\n\
         from plexi_sdk.ui import Column\n\n\
         NAMES = {FocusGained: 'gained', FocusLost: 'lost', PaneShown: 'shown', PaneHidden: 'hidden'}\n\
         LOG = []\n\n\
         def init(size, args):\n\
         \x20   return [SetTitle('log:')]\n\n\
         def update(event):\n\
         \x20   name = NAMES.get(type(event))\n\
         \x20   if name is None:\n\
         \x20       return []\n\
         \x20   LOG.append(name)\n\
         \x20   return [SetTitle('log:' + ','.join(LOG))]\n\n\
         def view():\n\
         \x20   return Column([])\n",
    )
    .expect("write main.py");
}

fn presence_log(h: &HostHarness, pane_id: PaneId) -> Option<String> {
    h.app
        .windows
        .iter()
        .find_map(|window| window.panes.get(&pane_id))
        .and_then(Pane::as_view)
        .and_then(|pane| match &pane.runtime {
            ViewRuntime::Python(p) => p.display_name().strip_prefix("log:").map(str::to_string),
            _ => None,
        })
}

/// Pump frames (visible, or logic-only when `hidden`) until the pane's event
/// log equals `expected`, then keep pumping to prove nothing else arrives.
fn expect_presence_log(h: &mut HostHarness, pane_id: PaneId, expected: &str, hidden: bool) {
    let pump = |h: &mut HostHarness| {
        if hidden {
            h.hidden_frame();
        } else {
            h.run_frames(1);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let start = std::time::Instant::now();
    while presence_log(h, pane_id).as_deref() != Some(expected) {
        pump(h);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "pane {pane_id} event log never reached {expected:?} (last: {:?})",
            presence_log(h, pane_id)
        );
    }
    for _ in 0..10 {
        pump(h);
    }
    assert_eq!(
        presence_log(h, pane_id).as_deref(),
        Some(expected),
        "pane {pane_id} received an extra event after reaching {expected:?}"
    );
}

/// A live Python view pane is told, in order and exactly once per transition,
/// when it is shown, hidden, focused and unfocused, across pane focus moves,
/// a hidden (logic-only) window, a context switch and pane zoom. A second plugin
/// pane acts as the unrelated control and only ever sees its own transitions.
#[test]
fn python_view_pane_receives_focus_and_visibility_events_in_order() {
    let dir_a = tempfile::tempdir().expect("plugin a dir");
    let dir_b = tempfile::tempdir().expect("plugin b dir");
    write_presence_probe(dir_a.path(), "presence-probe-a");
    write_presence_probe(dir_b.path(), "presence-probe-b");
    let mut h = HostHarness::new();
    h.app
        .trust_plugin_path_for_test(&dir_a.path().to_string_lossy());

    h.app
        .launch_view_by_path_with_layout(&dir_a.path().to_string_lossy(), None, None, &[])
        .expect("launch probe a");
    let pane_a = *h.state().open_panes.last().expect("pane a appears");
    expect_presence_log(&mut h, pane_a, "shown,gained", false);

    // B opens and takes focus: A loses it, B starts from scratch.
    let before = h.state().open_panes;
    h.app
        .trust_plugin_path_for_test(&dir_b.path().to_string_lossy());
    h.app
        .launch_view_by_path_with_layout(&dir_b.path().to_string_lossy(), None, None, &[])
        .expect("launch probe b");
    let pane_b = h
        .state()
        .open_panes
        .into_iter()
        .find(|id| !before.contains(id))
        .expect("pane b appears");
    expect_presence_log(&mut h, pane_b, "shown,gained", false);
    expect_presence_log(&mut h, pane_a, "shown,gained,lost", false);

    // Focus moves back to A: B only loses focus, it stays visible.
    h.focus_pane(pane_a);
    expect_presence_log(&mut h, pane_a, "shown,gained,lost,gained", false);
    expect_presence_log(&mut h, pane_b, "shown,gained,lost", false);

    // Fully hidden host window (logic-only passes, `App::ui` never runs): the
    // focused pane loses focus before it is hidden, the other is just hidden.
    h.run_hidden_frames(2);
    expect_presence_log(&mut h, pane_a, "shown,gained,lost,gained,lost,hidden", true);
    expect_presence_log(&mut h, pane_b, "shown,gained,lost,hidden", true);

    // Window returns: both are shown, only the focused pane regains focus.
    expect_presence_log(
        &mut h,
        pane_a,
        "shown,gained,lost,gained,lost,hidden,shown,gained",
        false,
    );
    expect_presence_log(&mut h, pane_b, "shown,gained,lost,hidden,shown", false);

    // Context switch away and back.
    let tmp = tempfile::tempdir().expect("secondary context root");
    push_secondary_context(&mut h, 1180_001, tmp.path());
    h.app.switch_workspace(1);
    expect_presence_log(
        &mut h,
        pane_a,
        "shown,gained,lost,gained,lost,hidden,shown,gained,lost,hidden",
        false,
    );
    expect_presence_log(
        &mut h,
        pane_b,
        "shown,gained,lost,hidden,shown,hidden",
        false,
    );
    h.app.switch_workspace(0);
    expect_presence_log(
        &mut h,
        pane_a,
        "shown,gained,lost,gained,lost,hidden,shown,gained,lost,hidden,shown,gained",
        false,
    );
    expect_presence_log(
        &mut h,
        pane_b,
        "shown,gained,lost,hidden,shown,hidden,shown",
        false,
    );

    // Zoom A: B is covered and hidden, A is untouched.
    let tile_a = h.app.windows[0]
        .tree
        .tiles
        .find_pane(&pane_a)
        .expect("tile a");
    h.app.windows[0].zoom_to(tile_a);
    expect_presence_log(
        &mut h,
        pane_b,
        "shown,gained,lost,hidden,shown,hidden,shown,hidden",
        false,
    );
    expect_presence_log(
        &mut h,
        pane_a,
        "shown,gained,lost,gained,lost,hidden,shown,gained,lost,hidden,shown,gained",
        false,
    );
    h.app.windows[0].clear_zoom();
    expect_presence_log(
        &mut h,
        pane_b,
        "shown,gained,lost,hidden,shown,hidden,shown,hidden,shown",
        false,
    );
}

#[test]
#[ignore = "requires-pty"]
fn changelog_escape_restores_pane_and_closed_escape_reaches_terminal() {
    use crate::app::input_owner::InputOwner;

    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    h.terminal_backend(pane).enable_input_tap();
    h.app.toggle_changelog();
    h.run_frames(1);
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.show_changelog, "Escape must close the changelog");
    assert!(h.app.focus_stack.is_empty());
    assert_eq!(h.app.host_input_owner(), InputOwner::Pane(pane));
    assert!(
        h.terminal_backend(pane).take_input_tap().is_empty(),
        "overlay must consume Escape"
    );

    h.run_frames(2);
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.show_changelog);
    assert!(h.app.focus_stack.is_empty());
    assert_eq!(h.app.host_input_owner(), InputOwner::Pane(pane));
    assert_eq!(h.terminal_backend(pane).take_input_tap(), b"\x1b");
}

#[test]
fn changelog_toolbar_and_click_away_close_focus_layer() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(3);
    let version: egui::Rect = h
        .ctx
        .data(|d| d.get_temp(egui::Id::new(("toolbar_ctl_rect", "version"))))
        .expect("version toolbar button");
    let click = |h: &mut HostHarness, pos: egui::Pos2| {
        for pressed in [true, false] {
            h.frame(egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            });
        }
    };
    click(&mut h, version.center());
    h.run_frames(2);
    assert!(h.app.show_changelog);
    assert_eq!(
        h.app.focus_stack.top().as_ref(),
        Some(&crate::app::FocusKind::Changelog)
    );
    click(&mut h, egui::pos2(10.0, 300.0));
    assert!(!h.app.show_changelog);
    assert!(h.app.focus_stack.is_empty());
    assert_eq!(
        h.app.host_input_owner(),
        crate::app::input_owner::InputOwner::Pane(pane)
    );

    h.run_frames(3);
    click(&mut h, version.center());
    h.run_frames(2);
    assert!(h.app.show_changelog);
    click(&mut h, version.center());
    assert!(!h.app.show_changelog);
    assert!(h.app.focus_stack.is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn titlebar_background_double_click_emits_zoom() {
    let mut h = HostHarness::new();
    h.ctx.data_mut(|d| {
        d.insert_temp(
            egui::Id::new("titlebar_test_action"),
            crate::platform::titlebar::DoubleClickAction::Maximize,
        )
    });
    h.run_frames(3);
    let row: egui::Rect = h
        .ctx
        .data(|d| d.get_temp(egui::Id::new("titlebar_row_rect")))
        .unwrap();
    let pos = egui::pos2(row.left() + 20.0, row.center().y);
    for (i, pressed) in [true, false, true, false].into_iter().enumerate() {
        h.frame(egui::RawInput {
            time: Some(1.0 + i as f64 * 0.05),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        });
    }
    let commands =
        &h.last_full_output.as_ref().unwrap().viewport_output[&egui::ViewportId::ROOT].commands;
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::Maximized(true))),
        "expected zoom, got {commands:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn titlebar_drag_and_exclusions_preserve_pointer_routing() {
    fn frame(
        h: &mut HostHarness,
        time: f64,
        events: Vec<egui::Event>,
    ) -> Vec<egui::ViewportCommand> {
        h.frame(egui::RawInput {
            time: Some(time),
            events,
            ..Default::default()
        });
        h.last_full_output.as_ref().unwrap().viewport_output[&egui::ViewportId::ROOT]
            .commands
            .clone()
    }
    fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }
    fn double_click(h: &mut HostHarness, pos: egui::Pos2) -> Vec<egui::ViewportCommand> {
        let mut commands = Vec::new();
        for (i, pressed) in [true, false, true, false].into_iter().enumerate() {
            commands.extend(frame(
                h,
                1.0 + i as f64 * 0.05,
                vec![egui::Event::PointerMoved(pos), button(pos, pressed)],
            ));
        }
        commands
    }
    let mut h = HostHarness::new();
    h.app.router.get_mut(0).name = "A visible title".to_owned().into();
    h.ctx.data_mut(|d| {
        d.insert_temp(
            egui::Id::new("titlebar_test_action"),
            crate::platform::titlebar::DoubleClickAction::Maximize,
        )
    });
    h.run_frames(3);
    let title: egui::Rect = h
        .ctx
        .data(|d| d.get_temp(egui::Id::new("titlebar_title_rect")))
        .unwrap();
    assert!(title.is_positive());
    let commands = double_click(&mut h, title.center());
    assert!(!commands.iter().any(|c| matches!(
        c,
        egui::ViewportCommand::Maximized(_) | egui::ViewportCommand::StartDrag
    )));

    let mut h = HostHarness::new();
    h.ctx.data_mut(|d| {
        d.insert_temp(
            egui::Id::new("titlebar_test_action"),
            crate::platform::titlebar::DoubleClickAction::Maximize,
        )
    });
    h.run_frames(3);
    let help: egui::Rect = h
        .ctx
        .data(|d| d.get_temp(egui::Id::new(("toolbar_ctl_rect", "help"))))
        .unwrap();
    frame(
        &mut h,
        1.0,
        vec![
            egui::Event::PointerMoved(help.center()),
            button(help.center(), true),
        ],
    );
    frame(&mut h, 1.05, vec![button(help.center(), false)]);
    assert!(
        h.app.show_shortcuts,
        "toolbar button must receive its click"
    );
    let mut h = HostHarness::new();
    h.ctx.data_mut(|d| {
        d.insert_temp(
            egui::Id::new("titlebar_test_action"),
            crate::platform::titlebar::DoubleClickAction::Maximize,
        )
    });
    h.run_frames(3);
    let help: egui::Rect = h
        .ctx
        .data(|d| d.get_temp(egui::Id::new(("toolbar_ctl_rect", "help"))))
        .unwrap();
    let commands = double_click(&mut h, help.center());
    assert!(!commands.iter().any(|c| matches!(
        c,
        egui::ViewportCommand::Maximized(_) | egui::ViewportCommand::StartDrag
    )));

    let mut h = HostHarness::new();
    h.run_frames(3);
    let row: egui::Rect = h
        .ctx
        .data(|d| d.get_temp(egui::Id::new("titlebar_row_rect")))
        .unwrap();
    let pos = egui::pos2(row.left() + 20.0, row.center().y);
    frame(
        &mut h,
        1.0,
        vec![egui::Event::PointerMoved(pos), button(pos, true)],
    );
    let commands = frame(
        &mut h,
        1.05,
        vec![egui::Event::PointerMoved(pos + egui::vec2(20.0, 0.0))],
    );
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::StartDrag)),
        "expected drag, got {commands:?}"
    );
}
