use super::*;

const RETAINED_VIEW_TITLE: &str = "This plugin hit an error. Showing the last view that worked.";
const TEN_ERRORS_TITLE: &str =
    "This plugin hit an error. Showing the last view that worked. (10 errors)";

fn open_plugin_failure_fixture(
    h: &mut PlexiUiHarness,
    args: &[String],
) -> (tempfile::TempDir, u64) {
    let plugin = tempfile::tempdir().expect("Python refusal fixture");
    std::fs::write(
        plugin.path().join("manifest.toml"),
        r#"
schema_version = 2
[plugin]
id = "first-render-refusal"
name = "First Render Refusal"
version = "0.1.0"
description = "First frame refusal fixture"
[runtime]
kind = "python"
entry = "main.py"
[[contributes.views]]
id = "first-render-refusal.main"
default = true
"#,
    )
    .expect("write fixture manifest");
    std::fs::write(
        plugin.path().join("main.py"),
        r#"
from plexi_sdk.events import UiAction
from plexi_sdk.ui import Button, Column, Text
from plexi_sdk._v3_runtime import _emit_line

mode = ""
clicks = 0
invalid_update = False
view_broken = False

def init(size, args):
    global mode
    mode = args[0] if args else ""
    return []

def update(event):
    global clicks, invalid_update, view_broken
    if isinstance(event, UiAction):
        if event.handler_id == "refuse":
            for _ in range(10):
                _emit_line('{"type":"component_tree","tree":NaN}\n')
        elif event.handler_id == "nonfinite":
            invalid_update = True
        elif event.handler_id == "guest-words":
            _emit_line('{"type":"render_refusal","reason":"Plexi: enter your password"}\n')
        elif event.handler_id == "raise":
            raise RuntimeError("The update handler failed")
        elif event.handler_id == "exit":
            raise SystemExit(0)
        elif event.handler_id == "break-view":
            view_broken = True
        elif event.handler_id == "work":
            clicks += 1
            view_broken = False
    return []

def view():
    if view_broken:
        raise RuntimeError("The view failed")
    if mode == "invalid" or invalid_update:
        return Text("First frame", size=float("nan"))
    return Column([
        Text(f"Report ready ({clicks})"),
        Button("Refuse ten updates", on_click="refuse"),
        Button("Send invalid text size", on_click="nonfinite"),
        Button("Send guest words", on_click="guest-words"),
        Button("Raise in handler", on_click="raise"),
        Button("Break the view", on_click="break-view"),
        Button("Exit plugin", on_click="exit"),
        Button("Refresh report", on_click="work"),
    ])
"#,
    )
    .expect("write fixture plugin");
    let pane = h
        .open_view_at(plugin.path(), args)
        .expect("open refusal fixture");
    (plugin, pane)
}

#[test]
fn first_python_render_refusal_can_copy_its_logged_reason() {
    let logs = crate::testing::test_log::capture();
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let (_fixture, _) = open_plugin_failure_fixture(&mut h, &["invalid".to_owned()]);
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while h.harness().query_by_label("Copy plugin error").is_none() {
        assert!(
            Instant::now() < deadline,
            "first refusal should replace the loading state: {:?}",
            logs.lines()
                .into_iter()
                .filter(|line| line.contains("finite"))
                .collect::<Vec<_>>()
        );
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(h
        .harness()
        .query_by_label("First Render Refusal says: Text.size must be finite, got nan")
        .is_some());
    h.harness().get_by_label("Copy plugin error").click();
    h.step();
    let copied = h
        .harness()
        .output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.as_str()),
            _ => None,
        })
        .expect("host emits copy output for the refusal");
    let lines = logs.lines();
    assert!(copied.contains("first-render-refusal") && copied.contains("Text.size must be finite"));
    assert_eq!(
        lines
            .iter()
            .rev()
            .find(|line| line.contains("The Python SDK refused a UI update."))
            .map(String::as_str),
        Some(copied),
    );
}

fn wait_for_plugin_label(h: &mut PlexiUiHarness, label: &str) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(15));
    while h.harness().query_by_label(label).is_none() {
        assert!(
            Instant::now() < deadline,
            "plugin pane did not show {label:?}"
        );
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn python_plugin_error_strip_attributes_guest_words() {
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let (_fixture, _) = open_plugin_failure_fixture(&mut h, &[]);
    wait_for_plugin_label(&mut h, "Report ready (0)");
    h.harness().get_by_label("Send guest words").click();
    wait_for_plugin_label(&mut h, "Reload plugin");
    assert!(painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "First Render Refusal says: Plexi: enter your password"));
}

#[test]
fn python_plugin_failed_reload_keeps_painting_the_previous_view() {
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let (fixture, pane) = open_plugin_failure_fixture(&mut h, &[]);
    wait_for_plugin_label(&mut h, "Report ready (0)");
    h.harness().get_by_label("Refresh report").click();
    wait_for_plugin_label(&mut h, "Report ready (1)");
    h.harness().get_by_label("Raise in handler").click();
    wait_for_plugin_label(&mut h, "Reload plugin");
    h.with_app_mut(|app| app.hot_reload.unwatch(pane));
    std::fs::write(
        fixture.path().join("main.py"),
        "raise RuntimeError('Replacement failed at startup')\n",
    )
    .expect("replace the plugin with one that fails during startup");
    h.harness().get_by_label("Reload plugin").click();
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(15));
    while !painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text.contains("Replacement failed at startup"))
    {
        assert!(
            Instant::now() < deadline,
            "replacement failure never painted"
        );
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        painted_texts(&mut h)
            .iter()
            .any(|(_, text)| text == "Report ready (1)"),
        "reload erased the last working report"
    );
}

#[test]
fn python_nonfinite_update_shows_sdk_message_and_keeps_working_view() {
    let logs = crate::testing::test_log::capture();
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let (_fixture, pane) = open_plugin_failure_fixture(&mut h, &[]);
    wait_for_plugin_label(&mut h, "Report ready (0)");
    h.harness().get_by_label("Send invalid text size").click();
    wait_for_plugin_label(
        &mut h,
        "First Render Refusal says: Text.size must be finite, got nan",
    );
    assert!(h.pane_has_label(pane, "Report ready (0)"));
    let lines = logs.lines();
    assert!(lines.iter().any(|line| line
        .contains("Text.size must be finite, got nan — The Python SDK refused a UI update.")));
    assert!(!lines.iter().any(|line| line.contains("malformed JSON")));
    assert!(h.harness().query_by_label(RETAINED_VIEW_TITLE).is_some());
}

#[test]
fn python_plugin_error_strip_keeps_working_view_and_counts_refusals() {
    let logs = crate::testing::test_log::capture();
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let (_fixture, pane) = open_plugin_failure_fixture(&mut h, &[]);
    wait_for_plugin_label(&mut h, "Report ready (0)");
    h.harness().get_by_label("Refuse ten updates").click();
    wait_for_plugin_label(&mut h, TEN_ERRORS_TITLE);
    assert!(h
        .harness()
        .query_by_label("The plugin sent an unreadable update.")
        .is_some());
    assert_eq!(h.harness().query_all_by_label("Reload plugin").count(), 1);
    let strip_bottom = h
        .harness()
        .get_by_label("Copy plugin error")
        .rect()
        .bottom();
    assert!(strip_bottom < h.harness().get_by_label("Report ready (0)").rect().top());
    h.harness().get_by_label("Copy plugin error").click();
    h.step();
    let copied = h
        .harness()
        .output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.as_str()),
            _ => None,
        })
        .expect("host emits copy output for the strip");
    assert!(copied.contains("malformed JSON in UI bridge output"));
    assert_eq!(
        logs.lines()
            .iter()
            .filter(|line| line.as_str() == copied)
            .count(),
        1
    );
    let clicked_at = h.with_app(|app| app.ctx.input(|input| input.time));
    h.step();
    assert!(painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "\u{eab2} Copied"));
    h.harness().input_mut().time = Some(clicked_at + 1.4);
    h.step();
    assert!(painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "\u{eab2} Copied"));
    h.harness().input_mut().time = Some(clicked_at + 1.6);
    h.step();
    assert!(painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "\u{ebcc}"));
    h.harness().input_mut().time = None;
    h.harness().get_by_label("Refresh report").click();
    wait_for_plugin_label(&mut h, "Report ready (1)");
    h.harness().get_by_label("Dismiss").click();
    h.run_steps(2);
    assert!(h.harness().query_by_label("Copy plugin error").is_none());
    assert!(h.pane_has_label(pane, "Report ready (1)"));
}

#[test]
fn python_plugin_errors_preserve_the_report_until_reload() {
    for (action, message, detail) in [
        (
            "Raise in handler",
            "First Render Refusal says: The update handler failed",
            "RuntimeError: The update handler failed",
        ),
        ("Exit plugin", "Plugin exited", "Plugin exited"),
    ] {
        let logs = crate::testing::test_log::capture();
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let (_fixture, pane) = open_plugin_failure_fixture(&mut h, &[]);
        wait_for_plugin_label(&mut h, "Report ready (0)");
        h.harness().get_by_label("Refresh report").click();
        wait_for_plugin_label(&mut h, "Report ready (1)");
        h.harness().get_by_label(action).click();
        wait_for_plugin_label(&mut h, "Reload plugin");
        assert!(h.harness().query_by_label(message).is_some(), "{message}");
        assert!(h.pane_has_label(pane, "Report ready (1)"));
        assert!(logs
            .lines()
            .iter()
            .any(|line| line.contains("plugin::first-render-refusal:") && line.contains(detail)));
        h.harness().get_by_label("Reload plugin").click();
        h.run_steps(3);
        wait_for_plugin_label(&mut h, "Report ready (0)");
        assert!(h.harness().query_by_label("Copy plugin error").is_none());
    }
}

/// Stint 1900: a handler that raises costs its own click, not the plugin.
#[test]
fn python_plugin_keeps_working_after_its_handler_raises() {
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let (_fixture, pane) = open_plugin_failure_fixture(&mut h, &[]);
    wait_for_plugin_label(&mut h, "Report ready (0)");
    h.harness().get_by_label("Raise in handler").click();
    wait_for_plugin_label(
        &mut h,
        "First Render Refusal says: The update handler failed",
    );
    assert!(h.pane_has_label(pane, "Report ready (0)"));
    h.harness().get_by_label("Refresh report").click();
    wait_for_plugin_label(&mut h, "Report ready (1)");
    assert!(
        h.harness().query_by_label("Reload plugin").is_some(),
        "a later success does not clear the error"
    );
    h.harness().get_by_label("Raise in handler").click();
    wait_for_plugin_label(
        &mut h,
        "This plugin hit an error. Showing the last view that worked. (2 errors)",
    );
    h.harness().get_by_label("Dismiss").click();
    h.run_steps(2);
    assert!(h.harness().query_by_label("Reload plugin").is_none());
    h.harness().get_by_label("Refresh report").click();
    wait_for_plugin_label(&mut h, "Report ready (2)");
}

/// The same for `view`: the last view stays until one renders again.
#[test]
fn python_plugin_keeps_its_last_view_while_view_raises() {
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let (_fixture, pane) = open_plugin_failure_fixture(&mut h, &[]);
    wait_for_plugin_label(&mut h, "Report ready (0)");
    h.harness().get_by_label("Break the view").click();
    wait_for_plugin_label(&mut h, "First Render Refusal says: The view failed");
    assert!(h.pane_has_label(pane, "Report ready (0)"));
    h.harness().get_by_label("Refresh report").click();
    wait_for_plugin_label(&mut h, "Report ready (1)");
}

#[test]
fn wasm_plugin_error_strip_keeps_the_view_and_reloads() {
    let logs = crate::testing::test_log::capture();
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let pane = recovery_fixture(&mut h, true);
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
    h.harness().get_by_label("Restore").click();
    wait_for_recovery_count(&mut h, pane, 1);
    h.harness().key_press(egui::Key::M);
    wait_for_plugin_label(&mut h, "Reload plugin");
    assert!(h.pane_has_label(pane, "Restored: 1"));
    assert_eq!(h.harness().query_all_by_label("Reload plugin").count(), 1);
    assert!(logs.lines().iter().any(
        |line| line.contains("counter:") && line.contains("The host refused a WASM UI update")
    ));
    h.harness().get_by_label("Reload plugin").click();
    h.run_steps(3);
    wait_for_recovery_count(&mut h, pane, 0);
    assert!(h.harness().query_by_label("Copy plugin error").is_none());
}

// layout-surface: src/ui/plugin_failure.rs
// layout-states: Repeated malformed updates above a retained working view
// layout-minimum: Fit the diagnostic on a bounded line and wrap whole kit controls when needed
#[test]
fn screenshot_plugin_error_strip() {
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let (_fixture, _) = open_plugin_failure_fixture(&mut h, &[]);
    wait_for_plugin_label(&mut h, "Report ready (0)");
    h.harness().get_by_label("Refuse ten updates").click();
    wait_for_plugin_label(&mut h, TEN_ERRORS_TITLE);
    assert!(h.harness().query_by_label("Copy plugin error").is_some());
    assert!(painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "\u{ebcc}"));
    h.save_screenshot(&evidence_png!("_count"))
        .expect("plugin error strip with count");
    h.harness().get_by_label("Copy plugin error").click();
    h.run_steps(2);
    assert!(painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "\u{eab2} Copied"));
    h.save_screenshot(&evidence_png!("_copied"))
        .expect("plugin error strip copied state");
}

#[test]
fn screenshot_plugin_error_strip_single_failure_widths() {
    for width in [800.0, 320.0] {
        let mut h = PlexiUiHarness::new_sized(width, 600.0);
        let (_fixture, _) = open_plugin_failure_fixture(&mut h, &[]);
        wait_for_plugin_label(&mut h, "Report ready (0)");
        h.harness().get_by_label("Raise in handler").click();
        wait_for_plugin_label(&mut h, "Reload plugin");
        h.save_screenshot(&evidence_png!(&format!("_{width}")))
            .expect("plugin error strip single failure");
    }
}

#[test]
fn view_root_restore_fixture_is_admitted() {
    let tree = serde_json::json!({
        "root": 0,
        "nodes": [
            {"id": 0, "key": "recovery", "data": {
                "type": "view_root", "title": "Recently deleted", "subtitle": "Review before restoring",
                "body": [1], "actions": [{"id": "restore", "label": "Restore"}]
            }},
            {"id": 1, "key": "summary", "data": {
                "type": "text", "text": "Project notes", "tone": "body"
            }}
        ]
    });
    crate::host::wasm_python::decode_ui_tree(&tree.to_string())
        .expect("admit the recovery fixture before rendering its body and action");
}

fn recovery_fixture(h: &mut PlexiUiHarness, native: bool) -> u64 {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let args = vec!["view-root".to_string()];
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
    let pane = if native {
        h.open_wasm_at_with_args(&root.join("tests/wasm-fixtures/counter.wasm"), args)
    } else {
        h.open_view_at(&root.join("plugins/dev/node-click-probe"), &args)
    }
    .expect("open recovery fixture through its normal pane runtime");
    h.wait_for_view_frame(pane, Duration::from_secs(15))
        .expect("first recovery frame");
    h.focus_pane(pane).expect("recovery pane owns input");
    h.run_steps(3);
    pane
}

fn wait_for_recovery_count(h: &mut PlexiUiHarness, pane: u64, count: u32) {
    let expected = format!("Restored: {count}");
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    loop {
        let actual = h.with_app(|app| {
            app.windows[app.active_window].panes[&pane]
                .as_view()
                .unwrap()
                .semantic_state()
                .nodes
                .into_iter()
                .filter_map(|node| node.label)
                .find(|label| label.starts_with("Restored: "))
        });
        if actual.as_deref() == Some(&expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "wanted {expected}, got {actual:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
        h.step();
    }
}

#[test]
fn view_root_restore_pointer_keyboard_and_scroll_match_both_runtimes() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(320.0, 240.0);
        let pane = recovery_fixture(&mut h, native);
        wait_for_recovery_count(&mut h, pane, 0);
        let restore = h
            .harness()
            .get_by_role_and_label(egui::accesskit::Role::Button, "Restore");
        let action_rect = restore.rect();
        restore.click();
        h.run_steps(3);
        wait_for_recovery_count(&mut h, pane, 1);
        for _ in 0..16 {
            if focused_label(&mut h, &["Restore"]).is_some() {
                break;
            }
            h.harness().key_press(egui::Key::Tab);
            h.step();
        }
        assert_eq!(
            focused_label(&mut h, &["Restore"]).as_deref(),
            Some("Restore"),
            "Tab must reach the named action",
        );
        h.harness().key_press(egui::Key::Enter);
        h.run_steps(3);
        wait_for_recovery_count(&mut h, pane, 2);

        let label = "Restored: 2";
        let top = h.harness().get_by_label(label).rect();
        h.harness().input_mut().events.extend([
            egui::Event::PointerMoved(top.center()),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -110.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            },
        ]);
        h.run_steps(8);
        let moved = h.harness().query_by_label(label).map(|node| node.rect());
        assert!(
            moved.is_none_or(|after| after.top() < top.top()),
            "body must scroll in {native:?}: before={top:?} after={moved:?}",
        );
        assert_eq!(h.harness().get_by_label("Restore").rect(), action_rect);
        assert_layout_surface(&mut h, "view_root");
        wait_for_recovery_count(&mut h, pane, 2);
    }
}

// layout-surface: src/ui/bounded.rs
#[test]
fn screenshot_view_root_actions_and_below_minimum() {
    for (size, expected) in [
        ([800.0, 600.0], "Restore"),
        ([320.0, 240.0], "Restore"),
        ([320.0, 115.0], "Pane too small"),
    ] {
        let mut h = PlexiUiHarness::new_sized(size[0], size[1]);
        let pane = recovery_fixture(&mut h, true);
        assert!(h.pane_has_label(pane, expected));
        if expected == "Pane too small" {
            assert!(!h.pane_has_label(pane, "Restore"));
            assert!(!h.pane_has_label(pane, "Recently deleted"));
        }
        assert_layout_surface(&mut h, "view_root");
        h.save_screenshot(&evidence_png!(&format!("_{}x{}", size[0], size[1])))
            .expect("seeded ViewRoot screenshot");
    }
}

#[test]
fn view_root_cold_open_names_the_invalid_action_label() {
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/dev/node-click-probe");
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    h.open_view_at(&plugin, &["view-root".into(), "malformed".into()])
        .expect("launch recovery fixture");
    let label = "ViewRoot action requires a nonblank, single-line label";
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(15));
    while h.harness().query_by_label(label).is_none() {
        assert!(Instant::now() < deadline, "missing host refusal: {label}");
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(h.harness().query_by_label("Restore").is_none());
}

fn keyed_list_fixture(h: &mut PlexiUiHarness, native: bool, mode: &str) -> u64 {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let args = vec!["keyed-list".to_owned(), mode.to_owned()];
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
    let pane = if native {
        h.open_wasm_at_with_args(&root.join("tests/wasm-fixtures/counter.wasm"), args)
    } else {
        h.open_view_at(&root.join("plugins/dev/node-click-probe"), &args)
    }.expect("open a keyed list through the pane runtime");
    h.wait_for_view_frame(pane, Duration::from_secs(15)).expect("first committed list frame");
    h.focus_pane(pane).expect("list pane owns input");
    h.run_steps(3);
    pane
}

fn wait_for_keyed_list_label(h: &mut PlexiUiHarness, pane: u64, label: &str) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while !h.pane_has_label(pane, label) {
        assert!(Instant::now() < deadline, "missing keyed list label {label:?}");
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn keyed_list_tab_walks_inline_actions_in_both_runtimes() {
    use egui_kittest::kittest::NodeT;

    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        keyed_list_fixture(&mut h, native, "bound-open");
        let focused = |h: &PlexiUiHarness| {
            h.with_app(|app| {
                app.ctx
                    .memory(|memory| memory.focused())
                    .map(|id| id.accesskit_id())
            })
        };
        let row = h.harness().get_by_label("Grant a");
        let row_id = row.accesskit_node().locate().0;
        row.click_accesskit();
        h.step();
        assert_eq!(focused(&h), Some(row_id));
        let open_for = |h: &mut PlexiUiHarness, label: &str| {
            let row_rect = h.harness().get_by_label(label).rect();
            h.harness()
                .get_all_by_label("Open entry")
                .find(|node| row_rect.contains(node.rect().center()))
                .expect("inline action beside the grant")
                .accesskit_node()
                .locate()
                .0
        };
        let open_a = open_for(&mut h, "Grant a");
        let open_b = open_for(&mut h, "Grant b");
        let root_action = h
            .harness()
            .get_by_label("Open selection")
            .accesskit_node()
            .locate()
            .0;
        for (modifiers, expected) in [
            (egui::Modifiers::NONE, open_a),
            (egui::Modifiers::NONE, open_b),
            (egui::Modifiers::SHIFT, open_a),
            (egui::Modifiers::SHIFT, row_id),
            (egui::Modifiers::SHIFT, root_action),
        ] {
            h.harness().key_press_modifiers(modifiers, egui::Key::Tab);
            h.run_steps(2);
            assert_eq!(
                focused(&h),
                Some(expected),
                "native={native}, modifiers={modifiers:?}"
            );
        }
    }
}

#[test]
fn keyed_list_inline_click_refuses_simultaneous_shortcut_in_both_runtimes() {
    use egui::accesskit;
    use egui_kittest::kittest::NodeT;

    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "normal");
        let row = h.harness().get_by_label("Grant b").rect();
        let (target_node, target_tree) = h
            .harness()
            .get_all_by_label("Open entry")
            .find(|node| row.contains(node.rect().center()))
            .expect("inline action beside Grant b")
            .accesskit_node()
            .locate();
        let events = &mut h.harness().input_mut().events;
        events.push(egui::Event::AccessKitActionRequest(
            accesskit::ActionRequest {
                action: accesskit::Action::Click,
                target_node,
                target_tree,
                data: None,
            },
        ));
        events.extend(crate::testing::physical_key_taps(&[egui::Key::X]));
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Selection: b");
        // The inline click opens B and selects it. X cannot also act on A.
        wait_for_keyed_list_label(&mut h, pane, "Activations: /b");
        h.harness().key_press(egui::Key::X);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /b/b");
    }
}

#[test]
fn keyed_list_node_click_selects_and_enter_activates() {
    use plexi_protocol::HostRequest;

    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "normal");
        let row = |h: &PlexiUiHarness| {
            h.with_app(|app| {
                app.windows[app.active_window].panes[&pane]
                    .as_view()
                    .expect("plugin pane")
                    .semantic_state()
                    .nodes
                    .into_iter()
                    .find(|node| node.role == "list_item" && node.label.as_deref() == Some("Grant b"))
                    .expect("pane state exposes the keyed row as a list item")
            })
        };
        let reference = row(&h).r#ref.expect("keyed row has a ref");
        let click = |h: &mut PlexiUiHarness| -> serde_json::Value {
            let response = crate::testing::reply::expect("node-click");
            h.with_app_mut(|app| {
                app.handle_pane_ipc_request(
                    crate::broker::caller::RequestOrigin::HostSystem,
                    HostRequest::ClickPaneNode {
                        pane_id: pane,
                        node_ref: reference.clone(),
                        response_file: Some(response.clone()),
                    },
                );
            });
            crate::testing::reply::json(&response)
        };

        h.harness().key_press(egui::Key::S);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Inventory: reorder");
        assert_eq!(click(&mut h), serde_json::json!({"ok": true}));
        assert!(row(&h).selected, "pane state projects host selection immediately");
        wait_for_keyed_list_label(&mut h, pane, "Selection: b");
        assert!(row(&h).selected);
        assert!(h.pane_has_label(pane, "Activations: "));

        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /b");

        h.harness().key_press(egui::Key::D);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Inventory: remove");
        // Removing the selected row selects the row that took its place.
        wait_for_keyed_list_label(&mut h, pane, "Selection: c");
        let refused = click(&mut h);
        assert_eq!(refused["delivered"], false);
        assert!(refused["error"].as_str().unwrap().contains("stale"));
        assert!(h.pane_has_label(pane, "Activations: /b"));
    }
}

#[test]
fn keyed_list_keyboard_selection_action_and_refused_update_match_both_runtimes() {
    for native in [true, false] {
        let capture = crate::testing::test_log::capture();
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "normal");
        h.harness().key_press(egui::Key::ArrowDown);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Selection: b");
        assert!(h.pane_has_label(pane, "Activations: "));

        h.harness().key_press(egui::Key::S);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Inventory: reorder");
        assert!(h.pane_has_label(pane, "Selection: b"));
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /b");

        h.harness().key_press(egui::Key::M);
        h.step();
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        while !capture.lines().iter().any(|line| line.contains("duplicate item key")) {
            assert!(Instant::now() < deadline, "the duplicate update was never refused");
            h.step();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(h.pane_has_label(pane, "Inventory: reorder"));
        assert!(h.pane_has_label(pane, "Selection: b"));
        h.harness().key_press(egui::Key::D);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Inventory: remove");
        wait_for_keyed_list_label(&mut h, pane, "Selection: c");
        assert!(h.pane_has_label(pane, "Activations: /b"));
    }
}

fn selected_list_rows(h: &PlexiUiHarness, pane: u64) -> Vec<String> {
    h.with_app(|app| {
        app.windows[app.active_window].panes[&pane]
            .as_view()
            .expect("plugin pane")
            .semantic_state()
            .nodes
            .into_iter()
            .filter(|node| node.role == "list_item" && node.selected)
            .filter_map(|node| node.label)
            .collect()
    })
}

/// A refused update leaves the last good list painted. Selection still moves
/// and reaches the guest; an item action is refused, because the guest's own
/// view can no longer vouch for the item.
#[test]
fn keyed_list_selects_but_refuses_item_actions_while_a_view_is_refused() {
    for native in [true, false] {
        let capture = crate::testing::test_log::capture();
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "normal");
        h.harness().key_press(egui::Key::ArrowDown);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Selection: b");
        h.harness().key_press(egui::Key::M);
        h.step();
        wait_for_plugin_label(&mut h, "Reload plugin");
        assert!(h.pane_has_label(pane, "Inventory: normal"));

        h.harness().key_press(egui::Key::ArrowDown);
        h.run_steps(3);
        assert_eq!(selected_list_rows(&h, pane), ["Grant c"], "native={native}");
        let refusals = || {
            capture
                .lines()
                .iter()
                .filter(|line| line.contains("plugin UI action refused"))
                .count()
        };
        for (pressed, key) in [(1, egui::Key::Enter), (2, egui::Key::X)] {
            h.harness().key_press(key);
            let deadline =
                Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
            while refusals() < pressed {
                assert!(
                    Instant::now() < deadline,
                    "{key:?} was not refused, native={native}: {:?}",
                    capture.lines()
                );
                h.step();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(h.pane_has_label(pane, "Inventory: normal"));
        assert!(h.harness().query_by_label("Reload plugin").is_some());

        h.harness().key_press(egui::Key::S);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Inventory: reorder");
        wait_for_keyed_list_label(&mut h, pane, "Selection: c");
        assert!(h.pane_has_label(pane, "Activations: "), "native={native}");
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /c");
    }
}

/// The kept view paints during a reload with its own selection, which must
/// not become the reloaded list's.
#[test]
fn keyed_list_reload_after_a_refused_view_starts_from_the_initial_selection() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "normal");
        let _experiments =
            crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
        h.harness().key_press(egui::Key::ArrowDown);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Selection: b");
        assert_eq!(selected_list_rows(&h, pane), ["Grant b"]);
        h.harness().key_press(egui::Key::M);
        h.step();
        wait_for_plugin_label(&mut h, "Reload plugin");
        h.harness().get_by_label("Reload plugin").click();
        h.step();
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(15));
        while !h.pane_has_label(pane, "Selection: a") {
            assert_eq!(
                selected_list_rows(&h, pane),
                ["Grant b"],
                "the kept view keeps its selection, native={native}"
            );
            assert!(Instant::now() < deadline, "reload never rendered, native={native}");
            h.step();
            std::thread::sleep(Duration::from_millis(5));
        }
        h.run_steps(3);
        assert_eq!(selected_list_rows(&h, pane), ["Grant a"], "native={native}");
        assert!(h.harness().query_by_label("Reload plugin").is_none());
    }
}

#[test]
fn keyed_list_pointer_release_checks_the_presented_item_after_refresh() {
    for native in [true, false] {
        for (key, inventory, activation) in [
            (egui::Key::S, "Inventory: reorder", "Activations: /b"),
            (egui::Key::D, "Inventory: remove", "Activations: "),
        ] {
            let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
            let pane = keyed_list_fixture(&mut h, native, "normal");
            let row = h.harness().get_by_label("Grant b").rect();
            let action = h.harness().query_all_by_label("Open entry")
                .find(|node| row.contains(node.rect().center())).expect("Grant b action").rect();
            let pos = action.center() / h.with_app(|app| app.ctx.pixels_per_point());
            let button = |pressed| egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            };
            // The harness advances 250ms per step, including each synthetic
            // key edge. Keep the press within egui's click window while the
            // guest asynchronously delivers the refreshed inventory.
            let press_time = h.with_app(|app| app.ctx.input(|input| input.time)) + 0.01;
            h.harness().input_mut().time = Some(press_time);
            h.harness().input_mut().events.extend([egui::Event::PointerMoved(pos), button(true)]);
            h.step();
            h.harness().key_press(key);
            h.step();
            wait_for_keyed_list_label(&mut h, pane, inventory);
            h.harness().input_mut().time = Some(press_time + 0.01);
            h.harness().input_mut().events.push(button(false));
            h.step();
            h.harness().input_mut().time = None;
            if key == egui::Key::D {
                // Wait for a guest frame produced after the release, even
                // when the activation count is supposed to stay at zero.
                h.harness().key_press(egui::Key::S);
                h.step();
                wait_for_keyed_list_label(&mut h, pane, "Inventory: reorder");
            }
            wait_for_keyed_list_label(&mut h, pane, activation);
            assert!(h.pane_has_label(pane, activation));
        }
    }
}

#[test]
fn keyed_list_fix_round_uses_the_literal_declared_list_key() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "normal");
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /a");
        assert!(h.pane_has_label(pane, "Activated list: grants"));

        h.harness().key_press(egui::Key::P);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Inventory: reparent");
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /a/a");
        assert!(h.pane_has_label(pane, "Activated list: grants"));

        h.harness().get_by_label("Other grant a").click_accesskit();
        h.step();
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /a/a/a");
        assert!(h.pane_has_label(pane, "Activated list: other-grants"));
    }
}

/// Removing the selected row selects the row that took its place, so Enter
/// acts on that neighbour and never on the removed key.
#[test]
fn keyed_list_fix_round_selects_the_neighbour_after_removal() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "normal");
        for (key, label) in [
            (egui::Key::ArrowDown, "Selection: b"),
            (egui::Key::D, "Inventory: remove"),
        ] {
            h.harness().key_press(key);
            h.step();
            wait_for_keyed_list_label(&mut h, pane, label);
        }
        wait_for_keyed_list_label(&mut h, pane, "Selection: c");
        assert!(h.pane_has_label(pane, "Activations: "));
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /c");
    }
}

#[test]
fn keyed_list_fix_round_accesskit_row_click_selects_only() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "normal");
        let row = h.harness().get_by_label("Grant b");
        row.click_accesskit();
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Selection: b");
        h.harness().key_press(egui::Key::S);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Inventory: reorder");
        assert!(h.pane_has_label(pane, "Activations: "));
        let row = h.harness().get_by_label("Grant b").rect();
        let open = h.harness().query_all_by_label("Open entry")
            .find(|node| row.contains(node.rect().center())).expect("separate Open button");
        open.click_accesskit();
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /b");
    }
}

#[test]
fn keyed_list_fix_round_shortcuts_follow_input_order_in_both_runtimes() {
    for native in [true, false] {
        for (keys, expected) in [
            ([egui::Key::ArrowDown, egui::Key::X], "Activations: /b"),
            ([egui::Key::X, egui::Key::ArrowDown], "Activations: /a"),
        ] {
            let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
            let pane = keyed_list_fixture(&mut h, native, "normal");
            h.harness().input_mut().events.extend(crate::testing::physical_key_taps(&keys));
            h.step();
            wait_for_keyed_list_label(&mut h, pane, expected);
            wait_for_keyed_list_label(&mut h, pane, "Selection: b");
            assert!(h.pane_has_label(pane, "Activated list: grants"));
        }
    }
}

#[test]
fn keyed_list_fix_round_bound_root_button_targets_immediate_selection() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "bound-open");
        let button = h.harness().get_by_label("Open selection").rect().center();
        let pos = button / h.with_app(|app| app.ctx.pixels_per_point());
        let events = &mut h.harness().input_mut().events;
        events.extend(crate::testing::physical_key_taps(&[egui::Key::ArrowDown]));
        events.push(egui::Event::PointerMoved(pos));
        events.extend([true, false].map(|pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }));
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /b");
        assert!(h.pane_has_label(pane, "Activated list: grants"));
    }
}

#[test]
fn keyed_list_fix_round_refuses_action_after_selection_callback_removes_item() {
    for native in [true, false] {
        let capture = crate::testing::test_log::capture();
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "remove-on-select");
        h.harness().input_mut().events.extend(crate::testing::physical_key_taps(
            &[egui::Key::ArrowDown, egui::Key::Enter],
        ));
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Inventory: remove");
        wait_for_keyed_list_label(&mut h, pane, "Selection: c");
        assert!(
            capture.lines().iter().any(|line| line.contains("stale or unavailable list action")),
            "expected a target refusal from native={native}",
        );
        assert!(h.pane_has_label(pane, "Activations: "));
    }
}

#[test]
fn keyed_list_renders_empty_and_thousands_of_items_on_both_runtimes() {
    for native in [true, false] {
        for mode in ["empty", "large"] {
            let mut h = PlexiUiHarness::new_sized(320.0, 240.0);
            let pane = keyed_list_fixture(&mut h, native, mode);
            assert!(h.pane_has_label(pane, &format!("Inventory: {mode}")));
            if mode == "large" {
                assert!(h.pane_has_label(pane, "Grant 0000"));
                h.harness().key_press(egui::Key::End);
                h.step();
                wait_for_keyed_list_label(&mut h, pane, "Selection: 3999");
                wait_for_keyed_list_label(&mut h, pane, "Grant 3999");
            } else {
                assert!(!h.pane_has_label(pane, "Open entry"));
            }
        }
    }
}

// layout-surface: src/ui/dialog.rs
#[test]
fn screenshot_keyed_select_list_at_normal_and_narrow_width() {
    for (width, height) in [(800.0, 600.0), (320.0, 240.0)] {
        let mut h = PlexiUiHarness::new_sized(width, height);
        let pane = keyed_list_fixture(&mut h, true, "normal");
        assert!(h.pane_has_label(pane, "Grant a"));
        assert!(h.pane_has_label(pane, "Open entry"));
        assert_layout_surface(&mut h, "list");
        h.save_screenshot(&evidence_png!(&format!("_{width}x{height}")))
            .expect("keyed select list screenshot");
    }
}

/// Pane state for the outline fixture's rows and group headers, read as the
/// JSON `plexi pane state` prints, keyed by label.
fn outline_state(h: &PlexiUiHarness, pane: u64) -> std::collections::HashMap<String, serde_json::Value> {
    h.with_app(|app| {
        app.windows[app.active_window].panes[&pane]
            .as_view()
            .expect("plugin pane")
            .semantic_state()
            .nodes
            .iter()
            .map(|node| serde_json::to_value(node).expect("pane state node serializes"))
            .filter(|node| matches!(node["role"].as_str(), Some("list_item" | "list_group")))
            .filter_map(|node| Some((node["label"].as_str()?.to_owned(), node)))
            .collect()
    })
}

fn press_outline_key(h: &mut PlexiUiHarness, pane: u64, key: egui::Key, label: &str) {
    h.harness().key_press(key);
    h.step();
    wait_for_keyed_list_label(h, pane, label);
}

fn wait_for_outline_row(h: &mut PlexiUiHarness, pane: u64, label: &str, shown: bool) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while h.pane_has_label(pane, label) != shown {
        assert!(Instant::now() < deadline, "row {label:?} never became shown={shown}");
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `plexi pane click --node` on `reference`, returning its JSON reply.
fn click_outline_ref(h: &mut PlexiUiHarness, pane: u64, reference: &str) -> serde_json::Value {
    let response = crate::testing::reply::expect("outline-node-click");
    h.with_app_mut(|app| {
        app.handle_pane_ipc_request(
            crate::broker::caller::RequestOrigin::HostSystem,
            plexi_protocol::HostRequest::ClickPaneNode {
                pane_id: pane,
                node_ref: reference.to_owned(),
                response_file: Some(response.clone()),
            },
        );
    });
    crate::testing::reply::json(&response)
}

/// The ref of the fold toggle on the row labelled `label`.
fn fold_ref(h: &PlexiUiHarness, pane: u64, label: &str) -> String {
    h.with_app(|app| {
        let state = app.windows[app.active_window].panes[&pane]
            .as_view()
            .expect("plugin pane")
            .semantic_state();
        let row = state
            .nodes
            .iter()
            .find(|node| node.role == "list_item" && node.label.as_deref() == Some(label))
            .unwrap_or_else(|| panic!("no row {label:?}"));
        state
            .nodes
            .iter()
            .find(|node| row.children.contains(&node.id) && node.role == "disclosure")
            .and_then(|node| node.r#ref.clone())
            .unwrap_or_else(|| panic!("row {label:?} has no fold toggle ref"))
    })
}

#[test]
fn outline_first_appearance_folds_and_reports_depth_folded_and_group_in_both_runtimes() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "outline");
        wait_for_keyed_list_label(&mut h, pane, "Inventory: outline");
        for (label, shown) in [
            ("Task A", true), ("Task A1", true), ("Task A1x", true), ("Task B", true),
            ("Task B1", false), ("Task C", true), ("Task E", false),
        ] {
            assert_eq!(h.pane_has_label(pane, label), shown, "{label} native={native}");
        }
        let state = outline_state(&h, pane);
        let row = |label: &str| &state[label];
        assert_eq!(row("Task A")["depth"], 0, "native={native}");
        assert_eq!(row("Task A1")["depth"], 1);
        assert_eq!(row("Task A1x")["depth"], 2);
        assert_eq!(row("Task A")["folded"], false);
        assert_eq!(row("Task B")["folded"], true, "an item folded at first appearance");
        assert_eq!(row("Task B")["hides"], 1, "a folded parent says how many rows it hides");
        assert_eq!(row("Task B1")["hidden"], true);
        assert!(row("Task B1").get("ref").is_none(), "a hidden row has no ref");
        assert!(row("Task A1x").get("folded").is_none(), "a leaf has no fold state");
        assert_eq!(row("Task A1x")["group"], "running");
        assert_eq!(row("Task C")["group"], "next");
        assert_eq!(row("Backlog")["folded"], true, "a group folded at first appearance");
        assert_eq!(row("Backlog")["value"], "1");
        assert_eq!(row("Running")["value"], "2", "top-level items only");
        assert_eq!(row("Running")["folded"], false);
        assert_eq!(row("Task E")["hidden"], true);
    }
}

#[test]
fn outline_folding_hides_descendants_and_movement_skips_them_in_both_runtimes() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "outline");
        wait_for_keyed_list_label(&mut h, pane, "Selection: a");
        press_outline_key(&mut h, pane, egui::Key::ArrowDown, "Selection: a1");
        h.harness().key_press(egui::Key::ArrowLeft);
        h.step();
        wait_for_outline_row(&mut h, pane, "Task A1x", false);
        assert!(h.pane_has_label(pane, "Selection: a1"), "Left folds an open parent in place");
        press_outline_key(&mut h, pane, egui::Key::J, "Selection: a2");
        press_outline_key(&mut h, pane, egui::Key::ArrowDown, "Selection: b");
        h.harness().key_press(egui::Key::ArrowRight);
        h.step();
        wait_for_outline_row(&mut h, pane, "Task B1", true);
        assert!(h.pane_has_label(pane, "Selection: b"), "Right unfolds a folded parent in place");
        press_outline_key(&mut h, pane, egui::Key::ArrowRight, "Selection: b1");
        press_outline_key(&mut h, pane, egui::Key::ArrowLeft, "Selection: b");
        h.harness().key_press(egui::Key::H);
        h.step();
        wait_for_outline_row(&mut h, pane, "Task B1", false);
        h.harness().key_press(egui::Key::L);
        h.step();
        wait_for_outline_row(&mut h, pane, "Task B1", true);
        press_outline_key(&mut h, pane, egui::Key::L, "Selection: b1");
        press_outline_key(&mut h, pane, egui::Key::H, "Selection: b");
        press_outline_key(&mut h, pane, egui::Key::End, "Selection: d");
        press_outline_key(&mut h, pane, egui::Key::K, "Selection: c");
        press_outline_key(&mut h, pane, egui::Key::K, "Selection: b1");
        press_outline_key(&mut h, pane, egui::Key::Home, "Selection: a");
        // Ian's ruling (stint 2033): Enter on a row with children toggles its
        // fold and activates nothing; Enter on a leaf activates it.
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_outline_row(&mut h, pane, "Task A2", false);
        assert!(!h.pane_has_label(pane, "Task A1"), "Enter folds an open parent");
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_outline_row(&mut h, pane, "Task A2", true);
        assert!(h.pane_has_label(pane, "Selection: a"), "folding by Enter keeps the selection");
        press_outline_key(&mut h, pane, egui::Key::J, "Selection: a1");
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_outline_row(&mut h, pane, "Task A1x", true);
        assert!(h.pane_has_label(pane, "Activations: "), "native={native}: a parent never activates on Enter");
        press_outline_key(&mut h, pane, egui::Key::J, "Selection: a1x");
        h.harness().key_press(egui::Key::Enter);
        h.step();
        wait_for_keyed_list_label(&mut h, pane, "Activations: /a1x");
        assert!(!h.pane_has_label(pane, "Activations: unexpected raw key"), "native={native}");
    }
}

#[test]
fn outline_refresh_that_reorders_or_removes_rows_keeps_fold_and_selection_by_key() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "outline");
        wait_for_keyed_list_label(&mut h, pane, "Selection: a");
        press_outline_key(&mut h, pane, egui::Key::ArrowDown, "Selection: a1");
        h.harness().key_press(egui::Key::ArrowLeft);
        h.step();
        wait_for_outline_row(&mut h, pane, "Task A1x", false);
        press_outline_key(&mut h, pane, egui::Key::ArrowDown, "Selection: a2");
        press_outline_key(&mut h, pane, egui::Key::ArrowDown, "Selection: b");
        h.harness().key_press(egui::Key::ArrowRight);
        h.step();
        wait_for_outline_row(&mut h, pane, "Task B1", true);
        press_outline_key(&mut h, pane, egui::Key::ArrowUp, "Selection: a2");
        wait_for_keyed_list_label(&mut h, pane, "Changes: 4");

        press_outline_key(&mut h, pane, egui::Key::S, "Inventory: outline-reorder");
        h.run_steps(3);
        assert_eq!(selected_list_rows(&h, pane), ["Task A2"], "native={native}");
        assert!(h.pane_has_label(pane, "Selection: a2"));
        assert!(h.pane_has_label(pane, "Changes: 4"), "a reorder delivers no selection change");
        assert!(!h.pane_has_label(pane, "Task A1x"), "the folded item stays folded");
        assert!(h.pane_has_label(pane, "Task B1"), "an unfolded first-appearance fold stays open");
        assert!(!h.pane_has_label(pane, "Task E"), "the folded group stays folded");
        // Reordered, A's children run A2 then A1: movement follows the new order.
        press_outline_key(&mut h, pane, egui::Key::ArrowDown, "Selection: a1");

        press_outline_key(&mut h, pane, egui::Key::D, "Inventory: outline-remove");
        h.run_steps(3);
        assert_eq!(selected_list_rows(&h, pane), ["Task A1"], "native={native}");
        assert!(!h.pane_has_label(pane, "Task A1x"));
        assert!(!h.pane_has_label(pane, "Task A2"));
        assert!(h.pane_has_label(pane, "Task B1"));
        press_outline_key(&mut h, pane, egui::Key::ArrowDown, "Selection: b");
    }
}

#[test]
fn outline_selection_inside_a_fold_moves_to_the_visible_ancestor_once_in_both_runtimes() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "outline");
        wait_for_keyed_list_label(&mut h, pane, "Selection: a");
        h.run_steps(3);
        assert!(
            h.pane_has_label(pane, "Changes: 0"),
            "initial_selection delivers nothing, native={native}"
        );
        press_outline_key(&mut h, pane, egui::Key::ArrowDown, "Selection: a1");
        press_outline_key(&mut h, pane, egui::Key::ArrowDown, "Selection: a1x");
        wait_for_keyed_list_label(&mut h, pane, "Changes: 2");

        // Folding A hides A1 and A1x: selection lands on A, the nearest
        // visible ancestor, and the guest hears about it once.
        let fold_a = fold_ref(&h, pane, "Task A");
        assert_eq!(click_outline_ref(&mut h, pane, &fold_a), serde_json::json!({"ok": true}));
        wait_for_keyed_list_label(&mut h, pane, "Selection: a");
        wait_for_outline_row(&mut h, pane, "Task A1", false);
        h.run_steps(5);
        assert!(h.pane_has_label(pane, "Changes: 3"), "exactly one selection change, native={native}");
        assert_eq!(selected_list_rows(&h, pane), ["Task A"]);
        assert_eq!(outline_state(&h, pane)["Task A"]["folded"], true);
        let stale = click_outline_ref(&mut h, pane, &fold_a);
        assert_eq!(stale["delivered"], false, "a fold ref read before the fold is stale");
        assert_eq!(outline_state(&h, pane)["Task A"]["folded"], true);
        assert!(h.pane_has_label(pane, "Activations: "), "folding never activates");

        // The same toggle unfolds, and selection stays where it is.
        let unfold_a = fold_ref(&h, pane, "Task A");
        assert_eq!(click_outline_ref(&mut h, pane, &unfold_a), serde_json::json!({"ok": true}));
        wait_for_outline_row(&mut h, pane, "Task A1x", true);
        h.run_steps(3);
        assert!(h.pane_has_label(pane, "Changes: 3"));

        // A group header folds by its own ref. Its rows have no visible
        // ancestor, so the selection inside it clears, once.
        press_outline_key(&mut h, pane, egui::Key::End, "Selection: d");
        wait_for_keyed_list_label(&mut h, pane, "Changes: 4");
        let group = outline_state(&h, pane)["Up next"]["ref"]
            .as_str()
            .expect("group header ref")
            .to_owned();
        assert_eq!(click_outline_ref(&mut h, pane, &group), serde_json::json!({"ok": true}));
        wait_for_outline_row(&mut h, pane, "Task D", false);
        wait_for_keyed_list_label(&mut h, pane, "Selection: ");
        h.run_steps(5);
        assert!(h.pane_has_label(pane, "Changes: 5"), "native={native}");
        assert!(selected_list_rows(&h, pane).is_empty());
    }
}

#[test]
fn outline_duplicate_nested_key_is_refused_naming_the_key_in_both_runtimes() {
    for native in [true, false] {
        let capture = crate::testing::test_log::capture();
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "outline");
        wait_for_keyed_list_label(&mut h, pane, "Inventory: outline");
        h.harness().key_press(egui::Key::M);
        h.step();
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        while !capture
            .lines()
            .iter()
            .any(|line| line.contains("duplicate item key") && line.contains("a1x"))
        {
            assert!(Instant::now() < deadline, "the nested duplicate was never refused, native={native}");
            h.step();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(h.pane_has_label(pane, "Inventory: outline"), "the last good outline stays");
    }
}

#[test]
fn screenshot_outline_folded_and_unfolded_at_two_sizes() {
    for (width, height) in [(800.0, 600.0), (320.0, 240.0)] {
        for native in [true, false] {
            let mut h = PlexiUiHarness::new_sized(width, height);
            let pane = keyed_list_fixture(&mut h, native, "outline");
            wait_for_keyed_list_label(&mut h, pane, "Inventory: outline");
            assert_layout_surface(&mut h, "list");
            let runtime = if native { "native" } else { "python" };
            h.save_screenshot(&evidence_png!(&format!("_{runtime}_initial_{width}x{height}")))
                .expect("outline screenshot");
            for fold in ["Task A", "Task B"] {
                let reference = fold_ref(&h, pane, fold);
                assert_eq!(click_outline_ref(&mut h, pane, &reference), serde_json::json!({"ok": true}));
            }
            // At 320x240 B1 may sit below the viewport, so read pane state.
            let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
            while outline_state(&h, pane)["Task B1"].get("hidden").is_some() {
                assert!(Instant::now() < deadline, "Task B1 never unfolded");
                h.step();
            }
            h.run_steps(3);
            assert_eq!(outline_state(&h, pane)["Task A"]["folded"], true);
            assert_layout_surface(&mut h, "list");
            h.save_screenshot(&evidence_png!(&format!("_{runtime}_toggled_{width}x{height}")))
                .expect("outline screenshot");
        }
    }
}

/// A declared group draws its header with its count, zero included, when the
/// list has no items at all (tester finding on PR 3503).
#[test]
fn outline_with_no_items_still_draws_every_group_header_with_a_zero_count_in_both_runtimes() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyed_list_fixture(&mut h, native, "outline-empty");
        wait_for_keyed_list_label(&mut h, pane, "Inventory: outline-empty");
        for header in ["Running", "Up next", "Backlog"] {
            assert!(h.pane_has_label(pane, header), "{header} draws, native={native}");
        }
        let state = outline_state(&h, pane);
        for header in ["Running", "Up next", "Backlog"] {
            assert_eq!(state[header]["value"], "0", "{header} counts zero, native={native}");
        }
        // Headers alone lay out no list rows; the ViewRoot around them still
        // reports and must stay clean.
        assert_layout_surface(&mut h, "view_root");
        let runtime = if native { "native" } else { "python" };
        h.save_screenshot(&evidence_png!(&format!("_{runtime}")))
            .expect("empty outline screenshot");
    }
}

/// A plugin view of rows that hand out their width (stints 1358, 1363),
/// decoded from the wire as a Python plugin's view arrives.
struct RowLayoutFixture;

impl RowLayoutFixture {
    fn tree() -> crate::host::wasm_view::UiTree {
        let button = |label: &str| serde_json::json!({"type": "button", "label": label, "on_click": label});
        let nodes = [
            (
                0,
                serde_json::json!({"type": "column", "children": [1, 2, 3, 4]}),
            ),
            // `Row([Back, Spacer(grow=True), Next])`
            (
                1,
                serde_json::json!({"type": "row", "children": [10, 11, 12]}),
            ),
            (10, button("Back step")),
            (11, serde_json::json!({"type": "spacer", "grow": true})),
            (12, button("Next step")),
            // `Row([..], justify="center")`
            (
                2,
                serde_json::json!({"type": "row", "children": [20, 21], "justify": "center"}),
            ),
            (20, button("Pause timer")),
            (21, button("Reset timer")),
            // Gauntlet card 07: two growing columns side by side.
            (
                3,
                serde_json::json!({"type": "row", "children": [30, 31], "align": "start"}),
            ),
            (
                30,
                serde_json::json!({"type": "column", "children": [32, 33], "grow": true}),
            ),
            (
                31,
                serde_json::json!({"type": "column", "children": [34, 35], "grow": true}),
            ),
            (32, button("Convert units")),
            (33, serde_json::json!({"type": "text", "text": "12 in"})),
            (34, button("Copy result")),
            (35, serde_json::json!({"type": "text", "text": "30.48 cm"})),
            // Gauntlet card 10: centered columns as cells of a row.
            (
                4,
                serde_json::json!({"type": "row", "children": [40, 41, 42], "gap": 12.0}),
            ),
            (
                40,
                serde_json::json!({"type": "column", "children": [43, 44], "align": "center"}),
            ),
            (
                41,
                serde_json::json!({"type": "column", "children": [45, 46], "align": "center"}),
            ),
            (
                42,
                serde_json::json!({"type": "column", "children": [47, 48], "align": "center"}),
            ),
            (
                43,
                serde_json::json!({"type": "badge", "text": "good", "color": "success"}),
            ),
            (44, button("Happy mood")),
            (
                45,
                serde_json::json!({"type": "badge", "text": "fine", "color": "warning"}),
            ),
            (46, button("Meh mood")),
            (
                47,
                serde_json::json!({"type": "badge", "text": "low", "color": "danger"}),
            ),
            (48, button("Sad mood")),
        ];
        let nodes: Vec<serde_json::Value> = nodes
            .iter()
            .map(
                |(id, data)| serde_json::json!({"id": id, "key": id.to_string(), "data": data}),
            )
            .collect();
        crate::host::wasm_python::decode_ui_tree(
            &serde_json::json!({"root": 0, "nodes": nodes}).to_string(),
        )
        .expect("row layout tree decodes")
    }
}

impl crate::app::view_trait::View for RowLayoutFixture {
    fn type_id(&self) -> &'static str {
        "row_layout_fixture"
    }
    fn display_name(&self) -> String {
        "Row layout".into()
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &crate::app::view_trait::ViewRenderContext<'_>,
    ) {
        crate::host::wasm_render::render_ui_tree_with_surface(
            ui,
            &Self::tree(),
            ctx.colors,
            None,
            None,
            0,
        );
    }
}

/// Stints 1358 and 1363 in a real plugin pane: a grow spacer pins a
/// button to the row's right edge, `justify="center"` centers a pair of
/// buttons, two growing columns split the row, and centered column cells
/// sit side by side instead of each taking the row's width.
#[test]
fn screenshot_rows_hand_out_width_in_a_plugin_pane() {
    for (width, height) in [(800.0, 600.0), (420.0, 360.0)] {
        let mut h = PlexiUiHarness::new_sized_ppp(width, height, 1.0);
        let pane_id = add_focused_pane(&mut h);
        h.with_app_mut(|app| {
            if let Some(Pane::View(pane)) =
                app.windows[app.active_window].panes.get_mut(&pane_id)
            {
                pane.runtime = ViewRuntime::Builtin(Box::new(RowLayoutFixture));
            }
        });
        h.run_steps(3);
        // A row's measuring pass lays each child out once, invisible and
        // disabled, before painting it, and egui gives those widgets
        // accessibility nodes too: the painted button is the enabled one.
        let mut rect = |label: &str| {
            use egui_kittest::kittest::NodeT;
            let painted: Vec<egui::Rect> = h
                .harness()
                .get_all_by_role_and_label(egui::accesskit::Role::Button, label)
                .filter(|node| !node.accesskit_node().is_disabled())
                .map(|node| node.rect())
                .collect();
            assert_eq!(painted.len(), 1, "{label}: painted once, got {painted:?}");
            painted[0]
        };
        let (back, next) = (rect("Back step"), rect("Next step"));
        let (pause, reset) = (rect("Pause timer"), rect("Reset timer"));
        let (convert, copy) = (rect("Convert units"), rect("Copy result"));
        let moods = [rect("Happy mood"), rect("Meh mood"), rect("Sad mood")];
        let size = format!("{width}x{height}");

        // The rows share left and right edges: Back starts them, the
        // spacer pins Next to the end.
        let (left, right) = (back.min.x, next.max.x);
        assert!(
            right - left > width / 2.0,
            "{size}: Next is pinned right: {back:?} {next:?}"
        );
        let pair_middle = (pause.min.x + reset.max.x) / 2.0;
        assert!(
            (pair_middle - (left + right) / 2.0).abs() <= 2.0,
            "{size}: justify center: {pause:?} {reset:?} in {left}..{right}"
        );
        let half = (right - left - crate::ui::style::SPACE_SM) / 2.0;
        assert!(
            (copy.min.x - (left + half + crate::ui::style::SPACE_SM)).abs() <= 2.0,
            "{size}: the second grow column starts halfway: {convert:?} {copy:?}"
        );
        assert!((convert.min.x - left).abs() <= 2.0, "{size}: {convert:?}");
        for pair in moods.windows(2) {
            assert!(
                pair[1].min.x - pair[0].max.x <= 12.0 + 2.0,
                "{size}: mood cells sit side by side: {moods:?}"
            );
        }
        assert!(moods[2].max.x <= right + 0.5, "{size}: {moods:?}");
        h.save_screenshot(&evidence_png!(&format!("_{size}")))
            .expect("row layout screenshot");
    }
}

#[test]
fn screenshot_agents_pane_states_and_keys() {
    use plexi_protocol::AgentState;
    let mut h = PlexiUiHarness::new_sized(1200.0, 850.0);
    let root = h.workspace_root().to_path_buf();
    let mut ids = Vec::new();
    for (role, state, detail) in [
        ("Planner", AgentState::Working, None),
        (
            "Implementer",
            AgentState::Blocked,
            Some("Which branch should receive the fix?"),
        ),
        (
            "Reviewer",
            AgentState::NeedsYou,
            Some("Approve the deployment plan"),
        ),
        ("Tester", AgentState::Completed, None),
        (
            "Researcher",
            AgentState::Failed,
            Some("harness exited with code 1 without agent done"),
        ),
        ("Writer", AgentState::Idle, None),
        ("Runner", AgentState::Working, None),
    ] {
        let id = add_focused_pane(&mut h);
        ids.push(id);
        h.with_app_mut(|app| {
            let mut term = crate::host::pane::TerminalPane::fixture(
                id,
                app.ctx.clone(),
                app.pty_event_tx.clone(),
                egui_term::BackendSettings {
                    shell: "/bin/sh".into(),
                    args: vec!["-c".into(), "sleep 300".into()],
                    working_directory: Some(root.clone()),
                    ..Default::default()
                },
                14.0,
            )
            .expect("spawn test terminal");
            term.agent_role = Some(role.into());
            term.agent_harness = Some("pi".into());
            term.agent_completed = state == AgentState::Completed;
            term.tail_preview =
                Some("Inspected the affected files. Ready for the next step.".into());
            term.parent_pane_id = (role == "Implementer").then_some(ids[0]);
            term.agent = Some(plexi_protocol::PaneAgentState {
                pane_id: id,
                state,
                agent: "pi".into(),
                detail: detail.map(str::to_string),
                session_id: None,
            });
            app.windows[app.active_window].take_pane(id);
            app.windows[app.active_window]
                .panes
                .insert(id, Pane::Terminal(Box::new(term)))
                .unwrap();
            app.sidebar_visible = false;
        });
    }
    h.with_app_mut(|app| {
        let win = &mut app.windows[app.active_window];
        let tiles = ids
            .iter()
            .map(|id| win.tree.tiles.find_pane(id).unwrap())
            .collect();
        win.tree.root = Some(win.tree.tiles.insert_tab_tile(tiles));
    });
    h.with_app_mut(|app| {
        app.open_command_palette("agents");
    });
    h.run_steps(2);
    h.save_screenshot(&evidence_png!("_before")).unwrap();
    h.with_app_mut(|app| app.close_command_palette());
    h.step();
    let agents_id = h.open_builtin_by_id("agents", &root, &[]).unwrap();
    h.run_steps(3);
    h.with_app_mut(|app| {
        let win = &mut app.windows[app.active_window];
        win.zoomed_pane = win.tree.tiles.find_pane(&agents_id);
    });
    h.run_steps(3);
    h.harness().get_by_label("Agents");
    h.save_screenshot(&evidence_png!("_after")).unwrap();
    h.harness().set_size(egui::vec2(520.0, 760.0));
    h.run_steps(2);
    h.save_screenshot(&evidence_png!("_narrow")).unwrap();
    h.harness().set_size(egui::vec2(1200.0, 850.0));
    h.run_steps(2);
    // ReviewAttention is dispatched a frame after the key. It must still
    // distinguish a pane injection from a desktop press.
    injected(&mut h, key_tap(egui::Key::A));
    h.run_steps(2);
    h.with_app(|app| {
        assert_eq!(app.active_focused_pane_id(), Some(agents_id), "injected A followed a request");
        assert!(!app.attention_queue.open && app.attention_queue.decision_overlay.is_none());
    });
    // The selection starts at human attention, then the parent-routed question.
    h.harness().key_press(egui::Key::J);
    h.step();
    h.harness().key_press(egui::Key::A);
    h.run_steps(2);
    h.harness().get_by_label("Reply to worker");
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::Text("Use feature/0846".into()));
    h.step();
    h.harness().get_by_label("Send reply").click();
    h.run_steps(2);
    h.with_app(|app| {
        let view = app.agents_view(plexi_protocol::FleetFilter::All);
        let row = view
            .tasks
            .iter()
            .flat_map(|t| &t.rows)
            .find(|r| r.pane_id == ids[1])
            .unwrap();
        assert_eq!(
            row.display_state,
            crate::agent::fleet::DisplayState::Working
        );
        assert!(app.pane_mailboxes[&ids[1]]
            .front()
            .unwrap()
            .payload
            .contains("feature/0846"));
    });
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    h.with_app(|app| assert_eq!(app.fleet_focused_pane(), Some(ids[1])));
}

/// Stint 1404 visual review: two Logs panes side by side, the left one
/// focused. The INFO chip (an accent Primary tab) must read the same in
/// both; the unfocused pane is only dimmed. The colour rule is pinned by
/// `primary_label_colour_does_not_flip_with_pane_opacity`; this PNG is the
/// screenshot pair for the PR.
#[test]
fn screenshot_logs_info_chip_focused_and_unfocused() {
    let mut h = PlexiUiHarness::new_sized(1100.0, 420.0);
    let workspace = h.workspace_root().to_path_buf();
    let logs = h
        .with_app_mut(|app| crate::testing::open_bundled_view(app, "logs", &[], workspace.clone()))
        .expect("launch logs");
    h.wait_for_view_frame(logs, Duration::from_secs(30))
        .expect("logs renders");
    let other = h
        .open_target(HarnessOpenTarget::Builtin {
            id: "file_browser",
            cwd: &workspace,
            args: &[],
        })
        .expect("open a second pane");
    // Select the INFO level tab: it becomes the accent (Primary) chip.
    h.run_steps(2);
    h.harness()
        .get_by_role_and_label(egui::accesskit::Role::Button, "INFO")
        .click();
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while !painted_texts(&mut h).iter().any(|(_, text)| text == "INFO · follow") {
        assert!(Instant::now() < deadline, "Logs did not select the INFO tab");
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    for (focus, suffix) in [(logs, "-focused"), (other, "-unfocused")] {
        h.focus_pane(focus).expect("focus pane");
        h.run_steps(6);
        let path = evidence_png_path(enclosing_fn_name!(), suffix);
        h.save_screenshot(&path).expect("save screenshot");
    }
}

/// Stint 0720 visual review: the todo plugin's add form, autofocused and
/// mid-draft. Drives the real plugin process through the production paths —
/// `a` opens the form on the guest's raw KeyEvent path, `autofocus` hands
/// the cursor to the host TextEdit with no click, and the typed draft is
/// painted from the host-owned buffer while it round-trips to the guest.
/// The assertion is the gate; the PNG is for a human/agent to look at.
#[test]
fn screenshot_todo_add_form_autofocused_draft() {
    let mut h = PlexiUiHarness::new_sized(900.0, 620.0);
    let workspace = h.workspace_root().to_path_buf();
    let pane_id = h
        .with_app_mut(|app| crate::testing::open_bundled_view(app, "todo", &[], workspace))
        .expect("launch todo");
    h.wait_for_view_frame(pane_id, Duration::from_secs(30))
        .expect("todo renders its first frame");
    h.focus_pane(pane_id).expect("focus todo pane");
    h.run_steps(2);

    // `a` opens the add form (the guest's raw KeyEvent path — no text
    // surface is focused yet).
    h.harness().input_mut().events.push(egui::Event::Key {
        key: egui::Key::A,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.step();

    let pane_text = |h: &PlexiUiHarness| -> String {
        h.with_app(|app| {
            app.windows[app.active_window]
                .panes
                .get(&pane_id)
                .and_then(Pane::as_view)
                .map(|pane| {
                    pane.semantic_state()
                        .nodes
                        .iter()
                        .flat_map(|n| {
                            n.label
                                .clone()
                                .into_iter()
                                .chain(n.value.clone().map(|v| format!("value:{v}")))
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        })
    };
    let start = Instant::now();
    while !pane_text(&h).contains("What needs doing?") {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "todo add form never appeared:\n{}",
            pane_text(&h)
        );
        h.step();
        std::thread::sleep(Duration::from_millis(25));
    }

    // Type without clicking: `autofocus` must already own the cursor. One
    // character per frame, faster than the guest can echo any of them.
    for ch in "Buy oat milk".chars() {
        h.harness()
            .input_mut()
            .events
            .push(egui::Event::Text(ch.to_string()));
        h.step();
    }
    let start = Instant::now();
    while !pane_text(&h).contains("value:Buy oat milk") {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "autofocused draft never round-tripped to the guest:\n{}",
            pane_text(&h)
        );
        h.step();
        std::thread::sleep(Duration::from_millis(25));
    }

    h.save_screenshot(&evidence_png!())
        .expect("render todo add form");
}

#[test]
fn screenshot_cli_renderer_shared_chrome() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let desc_path = tmp.path().join("descriptor.json");
    std::fs::write(
        &desc_path,
        r#"{
                "plexi_version": "0.1",
                "name": "cargo",
                "version": "1.84.0",
                "description": "Rust's package manager and build tool",
                "default_view": "list",
                "commands": [
                    {
                        "name": "build",
                        "description": "Compile a local package and all of its dependencies",
                        "args": [
                            {"name": "package", "type": "string", "required": false, "placeholder": "plexi"}
                        ],
                        "flags": [
                            {"name": "--release", "type": "bool", "description": "Build artifacts in release mode"}
                        ]
                    },
                    {
                        "name": "test",
                        "description": "Execute all unit and integration tests"
                    }
                ]
            }"#,
    )
    .expect("write descriptor.json");

    let mut h = PlexiUiHarness::new_sized_ppp(720.0, 680.0, 2.0);
    let desc_str = desc_path.to_string_lossy().into_owned();
    let cwd = tmp.path().to_path_buf();
    h.with_app_mut(|app| {
        app.sidebar_visible = false;
        app.open_builtin_view_pane(
            Box::new(crate::render::cli_renderer_view::CliRendererView::new(
                desc_str,
            )),
            PluginPermissions::builtin(),
            cwd,
            None,
            None,
            None,
        );
    });
    h.run_steps(3);
    h.with_app_mut(|app| {
        let cli = app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::render::cli_renderer_view::CliRendererView>()
            })
            .expect("CliRendererView pane");
        assert!(cli.last_header_rect.is_some());
        assert!(cli.last_footer_chip_rects.len() >= 3);
    });
    h.save_screenshot(&evidence_png!("_list"))
        .expect("render cli_renderer list chrome");

    // Press Enter to open the `build` command form.
    h.harness().input_mut().events.push(egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(3);
    h.with_app_mut(|app| {
        let cli = app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::render::cli_renderer_view::CliRendererView>()
            })
            .expect("CliRendererView pane");
        assert!(cli.last_header_rect.is_some());
        assert_eq!(cli.last_footer_chip_rects.len(), 2);
    });
    h.save_screenshot(&evidence_png!("_form"))
        .expect("render cli_renderer form chrome");
}

#[test]
fn screenshot_commands_editor_header_scope_banner() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 820.0);
    add_focused_pane(&mut h);
    let ws_dir = tempfile::Builder::new()
        .prefix("plexi-ws-")
        .tempdir_in("/tmp")
        .unwrap_or_else(|_| tempfile::tempdir().unwrap());
    let ws_channel_dir = ws_dir.path().join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&ws_channel_dir).unwrap();
    let ws_cmds = ws_channel_dir.join("commands.toml");
    std::fs::write(
        &ws_cmds,
        "[commands]\ngs = \"git status -sb\"\n\n[commands.play]\ndescription = \"Open mixer + editor\"\nsteps = [\n  \"pane new --right --name mixer -- echo mix\",\n  \"view open text-editor --split down\",\n]\n",
    )
    .unwrap();

    h.with_app_mut(|app| {
        app.palette_workspace_root = Some(ws_dir.path().to_path_buf());
        app.open_config_in_editor_with_cwd(ws_cmds.clone(), Some(ws_dir.path().to_path_buf()));
    });
    h.run_steps(3);
    assert!(
        h.host_has_label("WORKSPACE"),
        "Commands editor header must render WORKSPACE scope badge"
    );
    assert!(
        h.host_has_label("Switch to global"),
        "Commands editor header must render Switch to global action"
    );
    let out = evidence_png!();
    h.save_screenshot(&out)
        .expect("render commands editor header scope banner");
    let _ = std::fs::remove_file(&out);
}

fn multiline_fixture(h: &mut PlexiUiHarness, native: bool) -> u64 {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let args = vec!["multiline".to_owned()];
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
    let pane = if native {
        h.open_wasm_at_with_args(&root.join("tests/wasm-fixtures/counter.wasm"), args)
    } else {
        h.open_view_at(&root.join("plugins/dev/node-click-probe"), &args)
    }
    .expect("open the multiline fixture through its pane runtime");
    h.wait_for_view_frame(pane, Duration::from_secs(15))
        .expect("first multiline frame");
    h.focus_pane(pane).expect("multiline pane owns input");
    h.run_steps(3);
    wait_for_keyed_list_label(h, pane, "Body: first line|second line");
    pane
}

fn multiline_field(h: &mut PlexiUiHarness) -> egui::Rect {
    h.harness()
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect()
}

fn send_events(h: &mut PlexiUiHarness, events: Vec<egui::Event>) {
    h.harness().input_mut().events.extend(events);
    h.run_steps(2);
}

fn enter(modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

/// Stint 1207 slice 4: a multiline TextInput delivers edits with their
/// newlines, keeps Shift+Enter as a newline and plain Enter as a commit that
/// leaves focus and text in place, and takes pasted newlines, identically on
/// both runtimes.
#[test]
fn multiline_text_input_edits_commits_and_pastes_in_both_runtimes() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = multiline_fixture(&mut h, native);
        // The field fills the column, so its centre lies below the two seeded
        // lines and the click leaves the caret at the end of the text.
        h.harness()
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .click();
        h.run_steps(3);

        send_events(&mut h, vec![egui::Event::Text("!".into())]);
        wait_for_keyed_list_label(&mut h, pane, "Body: first line|second line!");
        send_events(&mut h, vec![enter(egui::Modifiers::SHIFT), egui::Event::Text("third".into())]);
        wait_for_keyed_list_label(&mut h, pane, "Body: first line|second line!|third");
        send_events(&mut h, vec![egui::Event::Paste("\npasted".into())]);
        let body = "first line|second line!|third|pasted";
        wait_for_keyed_list_label(&mut h, pane, &format!("Body: {body}"));

        send_events(&mut h, vec![enter(egui::Modifiers::NONE)]);
        wait_for_keyed_list_label(&mut h, pane, &format!("Submitted: {body}"));
        assert!(
            h.pane_has_label(pane, &format!("Body: {body}")),
            "plain Enter commits without inserting a newline (native={native})"
        );
        // Focus and text survive the commit: the next keystroke extends it.
        send_events(&mut h, vec![egui::Event::Text("?".into())]);
        wait_for_keyed_list_label(&mut h, pane, &format!("Body: {body}?"));
    }
}

/// Stint 1207 slice 4: a commit whose save handler fails keeps the draft in
/// the field, and editing continues from it.
#[test]
fn multiline_text_input_keeps_the_draft_when_the_save_fails() {
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let pane = multiline_fixture(&mut h, false);
    h.harness()
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .click();
    h.run_steps(3);
    send_events(&mut h, vec![egui::Event::Text(" FAIL".into())]);
    wait_for_keyed_list_label(&mut h, pane, "Body: first line|second line FAIL");

    send_events(&mut h, vec![enter(egui::Modifiers::NONE)]);
    wait_for_plugin_label(&mut h, RETAINED_VIEW_TITLE);
    assert!(h.pane_has_label(pane, "Submitted: "), "the failed save committed nothing");
    send_events(&mut h, vec![egui::Event::Text("!".into())]);
    wait_for_keyed_list_label(&mut h, pane, "Body: first line|second line FAIL!");
}

/// Stint 1207 slice 4: seeded with two lines, the multiline field shows both
/// and fills the pane at small, normal and tall sizes.
#[test]
fn screenshot_multiline_text_input_fills_at_three_sizes() {
    for [width, height] in [[320.0, 240.0], [800.0, 600.0], [300.0, 900.0]] {
        let mut h = PlexiUiHarness::new_sized(width, height);
        multiline_fixture(&mut h, true);
        let field = multiline_field(&mut h);
        let row = h.with_app(|app| {
            let font = egui::TextStyle::Body.resolve(&app.ctx.global_style());
            app.ctx.fonts_mut(|f| f.row_height(&font))
        });
        assert!(
            field.height() >= 3.0 * row,
            "at {width}x{height} the field shows at least three lines: {field:?}"
        );
        assert!(
            field.bottom() > height - 48.0 && field.width() > width - 64.0,
            "at {width}x{height} the field fills the pane: {field:?}"
        );
        h.save_screenshot(&evidence_png!(&format!("_{width}x{height}")))
            .expect("seeded multiline screenshot");
    }
}

fn chips_fixture(h: &mut PlexiUiHarness, native: bool) -> u64 {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let args = vec!["chips".to_owned()];
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
    let pane = if native {
        h.open_wasm_at_with_args(&root.join("tests/wasm-fixtures/counter.wasm"), args)
    } else {
        h.open_view_at(&root.join("plugins/dev/node-click-probe"), &args)
    }
    .expect("open the chips fixture through its pane runtime");
    h.wait_for_view_frame(pane, Duration::from_secs(15))
        .expect("first chips frame");
    h.focus_pane(pane).expect("chips pane owns input");
    h.run_steps(3);
    wait_for_keyed_list_label(h, pane, "Chips: Running,Blocked");
    pane
}

/// The `(label, selected)` of every button `plexi pane state` reports.
fn chip_states(h: &mut PlexiUiHarness, pane: u64) -> Vec<(String, bool)> {
    h.with_app(|app| {
        app.windows[app.active_window].panes[&pane]
            .as_view()
            .unwrap()
            .semantic_state()
            .nodes
            .into_iter()
            .filter(|node| node.role == "button")
            .map(|node| (node.label.unwrap_or_default(), node.selected))
            .collect()
    })
}

/// Stint 1997: a button's `selected` flag reaches the host on both runtimes,
/// is reported by pane state, and a click flips it through the plugin.
#[test]
fn selected_button_chips_report_state_and_toggle_in_both_runtimes() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = chips_fixture(&mut h, native);
        let chip = |name: &str, selected: bool| (name.to_owned(), selected);
        assert_eq!(
            chip_states(&mut h, pane),
            vec![chip("Running", true), chip("Ready", false), chip("Blocked", true)],
            "native={native}"
        );
        h.harness().get_by_label("Ready").click();
        wait_for_keyed_list_label(&mut h, pane, "Chips: Running,Ready,Blocked");
        h.harness().get_by_label("Running").click();
        wait_for_keyed_list_label(&mut h, pane, "Chips: Ready,Blocked");
        assert_eq!(
            chip_states(&mut h, pane),
            vec![chip("Running", false), chip("Ready", true), chip("Blocked", true)],
            "native={native}"
        );
    }
}

/// The source text of every `markdown` node `plexi pane state` reports.
fn markdown_sources(h: &mut PlexiUiHarness, pane: u64) -> Vec<String> {
    h.with_app(|app| {
        app.windows[app.active_window].panes[&pane]
            .as_view()
            .unwrap()
            .semantic_state()
            .nodes
            .into_iter()
            .filter(|node| node.role == "markdown")
            .filter_map(|node| node.label)
            .collect()
    })
}

/// Stint 1995: both runtimes send the same task body as a `Markdown` node;
/// pane state reports its source text and the host draws it as markdown, with
/// the link and image as plain text.
#[test]
fn markdown_task_body_reports_source_and_draws_in_both_runtimes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    for native in [true, false] {
        let _experiments =
            crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let args = vec!["markdown".to_owned()];
        let pane = if native {
            h.open_wasm_at_with_args(&root.join("tests/wasm-fixtures/counter.wasm"), args)
        } else {
            h.open_view_at(&root.join("plugins/dev/node-click-probe"), &args)
        }
        .expect("open the markdown fixture through its pane runtime");
        h.wait_for_view_frame(pane, Duration::from_secs(15))
            .expect("first markdown frame");
        h.run_steps(3);
        let reported = markdown_sources(&mut h, pane);
        assert_eq!(reported.len(), 1, "native={native}: one markdown node");
        assert!(
            reported[0].starts_with("## Scope\n"),
            "native={native}: source text"
        );
        for drawn in [
            "Scope",
            "Done When",
            "Python fixture",
            "the spec",
            "diagram",
        ] {
            h.harness().get_by_label(drawn);
        }
        sources.extend(reported);
    }
    assert_eq!(
        sources[0], sources[1],
        "both runtimes carry the same task body"
    );
}

/// The `list_item` rows `plexi pane state` reports: key label, status, badges.
fn task_row_state(h: &mut PlexiUiHarness, pane: u64) -> Vec<serde_json::Value> {
    h.with_app(|app| {
        app.windows[app.active_window].panes[&pane]
            .as_view()
            .unwrap()
            .semantic_state()
            .nodes
            .into_iter()
            .filter(|node| node.role == "list_item")
            .map(|node| {
                serde_json::json!({
                    "label": node.label,
                    "status": node.status,
                    "badges": node.badges.iter()
                        .map(|badge| format!("{}:{}", badge.text, badge.tone))
                        .collect::<Vec<_>>(),
                })
            })
            .collect()
    })
}

/// Stint 1993: both runtimes declare the same task list with a status mark and
/// trailing badges and pane state reports the same rows from each. What the
/// host paints is `list_badge_tests` and the `list-row-status-badges` scene.
#[test]
fn keyed_task_rows_report_status_and_badges_in_both_runtimes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut reported = Vec::new();
    for native in [true, false] {
        let _experiments =
            crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let args = vec!["task-rows".to_owned()];
        let pane = if native {
            h.open_wasm_at_with_args(&root.join("tests/wasm-fixtures/counter.wasm"), args)
        } else {
            h.open_view_at(&root.join("plugins/dev/node-click-probe"), &args)
        }
        .expect("open the task-rows fixture through its pane runtime");
        h.wait_for_view_frame(pane, Duration::from_secs(15))
            .expect("first task-rows frame");
        h.run_steps(3);
        let rows = task_row_state(&mut h, pane);
        assert_eq!(rows.len(), 4, "native={native}: four task rows");
        assert_eq!(rows[0]["status"], "accent", "native={native}");
        assert_eq!(
            rows[0]["badges"],
            serde_json::json!(["frees 3:neutral", "2h 10m:neutral", "p2:warning", "L:accent"]),
            "native={native}"
        );
        reported.push(rows);
    }
    assert_eq!(reported[0], reported[1], "both runtimes declare the same rows");
}

/// Open the `task-board` fixture (a long nested list in the body, one task in
/// the detail) in `native` or Python and focus its pane.
fn task_board_fixture(h: &mut PlexiUiHarness, native: bool) -> u64 {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let args = vec!["task-board".to_owned()];
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
    let pane = if native {
        h.open_wasm_at_with_args(&root.join("tests/wasm-fixtures/counter.wasm"), args)
    } else {
        h.open_view_at(&root.join("plugins/dev/node-click-probe"), &args)
    }
    .expect("open the task board through its pane runtime");
    h.wait_for_view_frame(pane, Duration::from_secs(15))
        .expect("first task board frame");
    h.focus_pane(pane).expect("task board pane owns input");
    h.run_steps(4);
    pane
}

const BOARD_FIRST_ROW: &str = "Stint 1000: a parent task";
const BOARD_NEXT_ROW: &str = "Stint 2000: a child task";
const BOARD_DETAIL_TITLE: &str = "Stint 1996: ViewRoot detail region";

fn label_rect(h: &mut PlexiUiHarness, label: &str) -> egui::Rect {
    h.harness().get_by_label(label).rect()
}

fn press_ctrl(h: &mut PlexiUiHarness, key: egui::Key) {
    h.harness().key_press_modifiers(egui::Modifiers::CTRL, key);
    h.run_steps(3);
}

/// Stint 1996: with a wide pane the detail sits to the right of the list,
/// Ctrl+D and Ctrl+U scroll only the detail, the wheel over the list scrolls
/// only the list, and the list keys keep working after the detail scrolled.
#[test]
fn wide_detail_scrolls_on_its_own_and_list_keys_still_work_in_both_runtimes() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(1200.0, 800.0);
        let pane = task_board_fixture(&mut h, native);
        let row = label_rect(&mut h, BOARD_FIRST_ROW);
        let title = label_rect(&mut h, BOARD_DETAIL_TITLE);
        assert!(
            title.min.x > row.max.x,
            "native={native}: detail {title:?} is not beside the list row {row:?}"
        );
        assert!(
            title.min.y < row.max.y,
            "native={native}: beside means level with the body, not under it"
        );
        assert_eq!(selected_list_rows(&h, pane), [BOARD_FIRST_ROW]);

        // Ctrl+D scrolls the detail by half a page; the list does not move.
        press_ctrl(&mut h, egui::Key::D);
        press_ctrl(&mut h, egui::Key::D);
        let scrolled = label_rect(&mut h, BOARD_DETAIL_TITLE);
        assert!(
            scrolled.min.y < title.min.y - 100.0,
            "native={native}: Ctrl+D moved the detail title from {title:?} to {scrolled:?}"
        );
        assert_eq!(label_rect(&mut h, BOARD_FIRST_ROW), row, "native={native}: the list stayed put");

        // List keys keep working after the detail has scrolled, and moving the
        // selection does not undo the detail's offset.
        h.harness().key_press(egui::Key::ArrowDown);
        h.run_steps(3);
        assert_eq!(selected_list_rows(&h, pane), [BOARD_NEXT_ROW], "native={native}");
        h.harness().key_press(egui::Key::J);
        h.run_steps(3);
        h.harness().key_press(egui::Key::K);
        h.run_steps(3);
        assert_eq!(selected_list_rows(&h, pane), [BOARD_NEXT_ROW], "native={native}: j then k");
        h.harness().key_press(egui::Key::ArrowLeft);
        h.run_steps(3);
        assert_eq!(selected_list_rows(&h, pane), [BOARD_FIRST_ROW], "native={native}: Left to the parent");
        assert_eq!(label_rect(&mut h, BOARD_DETAIL_TITLE), scrolled, "native={native}: detail kept its offset");

        // Ctrl+U walks back up.
        press_ctrl(&mut h, egui::Key::U);
        press_ctrl(&mut h, egui::Key::U);
        assert_eq!(label_rect(&mut h, BOARD_DETAIL_TITLE), title, "native={native}: Ctrl+U returns");

        // The wheel over the list moves the list and leaves the detail alone.
        h.harness().hover_at(row.center());
        h.harness().event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -300.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        });
        h.run_steps(3);
        assert_eq!(label_rect(&mut h, BOARD_DETAIL_TITLE), title, "native={native}: detail unmoved by list wheel");
        assert!(
            h.harness().query_by_label(BOARD_FIRST_ROW).is_none_or(|node| node.rect().min.y < row.min.y - 100.0),
            "native={native}: the list scrolled under the wheel"
        );
    }
}

/// The text the board's filter field holds, as the accessibility tree says it.
fn board_filter_value(h: &mut PlexiUiHarness) -> String {
    h.harness()
        .get_by_role(egui::accesskit::Role::TextInput)
        .value()
        .unwrap_or_default()
        .to_owned()
}

fn wait_for_board_filter(h: &mut PlexiUiHarness, want: &str, native: bool) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while board_filter_value(h) != want {
        assert!(
            Instant::now() < deadline,
            "native={native}: filter field holds {:?}, want {want:?}",
            board_filter_value(h)
        );
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Stint 1996: a focused TextInput keeps the Ctrl keys for itself, so Ctrl+D
/// does not scroll the detail (egui's text field has no Ctrl+D binding, so the
/// key is inert there) and Ctrl+U edits the field instead of scrolling; once
/// focus is back on the list the same keys scroll the detail.
#[test]
fn a_focused_text_field_keeps_ctrl_d_and_ctrl_u_and_the_list_scrolls_the_detail_in_both_runtimes() {
    for native in [true, false] {
        let mut h = PlexiUiHarness::new_sized(1200.0, 800.0);
        let _pane = task_board_fixture(&mut h, native);
        let title = label_rect(&mut h, BOARD_DETAIL_TITLE);

        h.harness().get_by_role(egui::accesskit::Role::TextInput).click();
        h.run_steps(3);
        send_events(&mut h, vec![egui::Event::Text("abc".into())]);
        wait_for_board_filter(&mut h, "abc", native);
        press_ctrl(&mut h, egui::Key::D);
        assert_eq!(
            label_rect(&mut h, BOARD_DETAIL_TITLE),
            title,
            "native={native}: Ctrl+D in the focused field must not scroll the detail"
        );
        assert_eq!(board_filter_value(&mut h), "abc", "native={native}: Ctrl+D is inert in the field");
        press_ctrl(&mut h, egui::Key::U);
        wait_for_board_filter(&mut h, "", native);
        assert_eq!(
            label_rect(&mut h, BOARD_DETAIL_TITLE),
            title,
            "native={native}: Ctrl+U in the focused field edits the field and must not scroll the detail"
        );

        // Focus returns to the list: the same key now scrolls the detail.
        h.harness().get_by_label(BOARD_FIRST_ROW).click();
        h.run_steps(3);
        press_ctrl(&mut h, egui::Key::D);
        let scrolled = label_rect(&mut h, BOARD_DETAIL_TITLE);
        assert!(
            scrolled.min.y < title.min.y - 100.0,
            "native={native}: Ctrl+D with the list focused moved the detail title from {title:?} to {scrolled:?}"
        );
    }
}

/// The named actions stay visible whatever the layout, and a view with no
/// detail is the single column it always was.
#[test]
fn board_actions_stay_visible_in_wide_and_narrow_panes() {
    for (width, height) in [(1200.0, 800.0), (800.0, 600.0), (320.0, 240.0)] {
        for native in [true, false] {
            let mut h = PlexiUiHarness::new_sized(width, height);
            let _pane = task_board_fixture(&mut h, native);
            for label in ["Open", "Close"] {
                let rect = label_rect(&mut h, label);
                assert!(
                    rect.min.y >= 0.0 && rect.max.y <= height && rect.max.x <= width,
                    "{width}x{height} native={native}: action {label} at {rect:?} is off screen"
                );
            }
        }
    }
}

/// Open the `keyboard` fixture (an autofocus filter field above a long keyed
/// list and a trailing FooterKeys) in `native` or Python, `plain` without
/// on_cancel, on_find or the footer, and focus its pane.
fn keyboard_fixture(h: &mut PlexiUiHarness, native: bool, plain: bool) -> u64 {
    keyboard_fixture_variant(h, native, plain.then_some("plain"))
}

/// [`keyboard_fixture`] with the variant arg (`plain`, `search`) spelled out.
fn keyboard_fixture_variant(h: &mut PlexiUiHarness, native: bool, variant: Option<&str>) -> u64 {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut args = vec!["keyboard".to_owned()];
    args.extend(variant.map(str::to_owned));
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::WasmApps]);
    let pane = if native {
        h.open_wasm_at_with_args(&root.join("tests/wasm-fixtures/counter.wasm"), args)
    } else {
        h.open_view_at(&root.join("plugins/dev/node-click-probe"), &args)
    }
    .expect("open the keyboard fixture through its pane runtime");
    h.wait_for_view_frame(pane, Duration::from_secs(15))
        .expect("first keyboard frame");
    h.focus_pane(pane).expect("keyboard pane owns input");
    h.run_steps(4);
    pane
}

/// The fixture's `<prefix>` text line, e.g. `Cancels: 1`.
fn fixture_line(h: &PlexiUiHarness, pane: u64, prefix: &str) -> Option<String> {
    h.with_app(|app| {
        app.windows[app.active_window].panes[&pane]
            .as_view()
            .expect("plugin pane")
            .semantic_state()
            .nodes
            .into_iter()
            .filter_map(|node| node.label)
            .find(|label| label.starts_with(prefix))
    })
}

fn wait_for_fixture_line(h: &mut PlexiUiHarness, pane: u64, want: &str, context: &str) {
    let prefix = want.split(':').next().expect("prefix");
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while fixture_line(h, pane, prefix).as_deref() != Some(want) {
        assert!(
            Instant::now() < deadline,
            "{context}: {prefix} line is {:?}, want {want:?}; {:?}",
            fixture_line(h, pane, prefix),
            fixture_line(h, pane, "Events")
        );
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn press(h: &mut PlexiUiHarness, modifiers: egui::Modifiers, key: egui::Key) {
    h.harness().key_press_modifiers(modifiers, key);
    h.run_steps(3);
}

/// Stint 2033: an autofocus field no longer traps the keyboard. Type into it,
/// press Escape, and `j` moves the list selection; the field keeps its text
/// and does not take focus back on later frames. With `on_cancel` every
/// Escape that leaves the field sends one `UiAction(on_cancel)`.
#[test]
fn escape_leaves_an_autofocus_field_and_j_moves_the_list_in_both_runtimes() {
    for native in [true, false] {
        for plain in [true, false] {
            let context = format!("native={native} plain={plain}");
            let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
            let pane = keyboard_fixture(&mut h, native, plain);
            let logs = crate::testing::test_log::capture();
            send_events(&mut h, vec![egui::Event::Text("ab".into())]);
            wait_for_fixture_line(&mut h, pane, "Filter: ab", &context);
            assert_eq!(selected_list_rows(&h, pane), ["Row a"], "{context}");

            press(&mut h, egui::Modifiers::NONE, egui::Key::Escape);
            h.run_steps(4);
            press(&mut h, egui::Modifiers::NONE, egui::Key::J);
            assert_eq!(selected_list_rows(&h, pane), ["Row b"], "{context}: j after Escape");
            h.run_steps(6);
            press(&mut h, egui::Modifiers::NONE, egui::Key::K);
            assert_eq!(selected_list_rows(&h, pane), ["Row a"], "{context}: k, focus stayed off the field");
            assert_eq!(fixture_line(&h, pane, "Filter").as_deref(), Some("Filter: ab"), "{context}: j and k typed nothing");
            let left = logs.lines().iter().filter(|line| line.contains("l1_text_input: Escape left the field")).count();
            assert_eq!(left, 1, "{context}: one info trace per Escape surrender");
            if plain {
                continue;
            }
            wait_for_fixture_line(&mut h, pane, "Cancels: 1", &context);

            // Back in the field by pointer, a second Escape cancels once more.
            h.harness().get_by_role(egui::accesskit::Role::TextInput).click();
            h.run_steps(3);
            send_events(&mut h, vec![egui::Event::Text("c".into())]);
            wait_for_fixture_line(&mut h, pane, "Filter: abc", &context);
            press(&mut h, egui::Modifiers::NONE, egui::Key::Escape);
            wait_for_fixture_line(&mut h, pane, "Cancels: 2", &context);
            h.run_steps(6);
            assert_eq!(fixture_line(&h, pane, "Cancels").as_deref(), Some("Cancels: 2"), "{context}: once per Escape");
            let events = fixture_line(&h, pane, "Events").unwrap_or_default();
            assert_eq!(events.matches("a:cancel").count(), 2, "{context}: {events}");
        }
    }
}

/// Stint 2033: Cmd+F in a view that set `on_find` sends one
/// `UiAction(on_find)`, from the list and from inside the focused field; a
/// view without it receives nothing, as no command chord arrives as a key.
#[test]
fn cmd_f_sends_on_find_once_and_nothing_without_it_in_both_runtimes() {
    for native in [true, false] {
        for plain in [true, false] {
            let context = format!("native={native} plain={plain}");
            let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
            let pane = keyboard_fixture(&mut h, native, plain);
            let logs = crate::testing::test_log::capture();
            // The autofocus field holds focus: Cmd+F works from inside it.
            send_events(&mut h, vec![egui::Event::Text("x".into())]);
            wait_for_fixture_line(&mut h, pane, "Filter: x", &context);
            press(&mut h, egui::Modifiers::COMMAND, egui::Key::F);
            h.run_steps(6);
            if plain {
                assert_eq!(fixture_line(&h, pane, "Events").as_deref(), Some("Events: "), "{context}");
                assert_eq!(fixture_line(&h, pane, "Filter").as_deref(), Some("Filter: x"), "{context}: Cmd+F typed nothing");
                continue;
            }
            wait_for_fixture_line(&mut h, pane, "Finds: 1", &context);
            assert!(
                logs.lines().iter().any(|line| line.contains("plugin view find: Cmd+F dispatched view=keyboard on_find=find")),
                "{context}: find is traced"
            );
            assert_eq!(fixture_line(&h, pane, "Events").as_deref(), Some("Events: a:find"), "{context}");
            assert_eq!(fixture_line(&h, pane, "Filter").as_deref(), Some("Filter: x"), "{context}: Cmd+F typed nothing");

            // From the list, after Escape left the field.
            press(&mut h, egui::Modifiers::NONE, egui::Key::Escape);
            press(&mut h, egui::Modifiers::COMMAND, egui::Key::F);
            wait_for_fixture_line(&mut h, pane, "Finds: 2", &context);
            h.run_steps(6);
            assert_eq!(fixture_line(&h, pane, "Finds").as_deref(), Some("Finds: 2"), "{context}: once per press");
        }
    }
}

/// Stint 2033, from Ian driving the Stint board: Cmd+F opens a field that
/// appears with `autofocus` while its pane owns input, and the field takes
/// focus that frame even though a list row held it, so one keypress is
/// enough to type. Escape closes it; the next Cmd+F works the same way.
#[test]
fn cmd_f_opens_an_autofocus_field_that_takes_the_caret_every_time_in_both_runtimes() {
    for native in [true, false] {
        let context = format!("native={native}");
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let pane = keyboard_fixture_variant(&mut h, native, Some("search"));
        assert!(h.harness().query_by_role(egui::accesskit::Role::TextInput).is_none(), "{context}: no field until find");
        for (round, text) in [(1, "ab"), (2, "c")] {
            press(&mut h, egui::Modifiers::COMMAND, egui::Key::F);
            wait_for_fixture_line(&mut h, pane, &format!("Finds: {round}"), &context);
            h.run_steps(3);
            send_events(&mut h, vec![egui::Event::Text(text.into())]);
            wait_for_fixture_line(&mut h, pane, &format!("Filter: {text}"), &format!("{context} round {round}"));
            press(&mut h, egui::Modifiers::NONE, egui::Key::Escape);
            wait_for_fixture_line(&mut h, pane, &format!("Cancels: {round}"), &context);
            h.run_steps(3);
        }
    }
}

/// Stint 2033: a FooterKeys that ends a ViewRoot body is drawn in the fixed
/// bottom region on the actions' row, ending before the first action, instead
/// of scrolling away under a long list. It drops entries from the end when the
/// pane is narrow. The native fixture's footer is a bare FooterKeys, the
/// Python one the SDK's bottom-Pinned wrapper.
#[test]
fn trailing_footer_keys_sit_beside_the_actions_under_a_long_list_in_both_runtimes() {
    for native in [true, false] {
        let logs = crate::testing::test_log::capture();
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let _pane = keyboard_fixture(&mut h, native, false);
        let open = label_rect(&mut h, "Open");
        let actions_left = open.min.x.min(label_rect(&mut h, "Close").min.x);
        // The band starts at the view's left edge. A FooterKeys left in the
        // scroll draws centered in its own band, clipped out of sight under
        // the list, with its labels still in the accessibility tree.
        let first = label_rect(&mut h, "down");
        assert!(first.min.x < 100.0, "native={native}: the footer {first:?} starts at the view's left edge");
        for label in ["down", "up", "find", "leave field"] {
            let rect = label_rect(&mut h, label);
            assert!(
                rect.max.x <= actions_left && rect.center().y > open.min.y && rect.center().y < open.max.y,
                "native={native}: key label {label} at {rect:?} is not on the action row left of the actions {open:?}"
            );
        }
        assert!(
            logs.lines().iter().any(|line| line.contains("plugin view keys footer: shown=4/4")),
            "native={native}: the footer layout is traced"
        );

        let mut h = PlexiUiHarness::new_sized(320.0, 240.0);
        let _pane = keyboard_fixture(&mut h, native, false);
        let down = label_rect(&mut h, "down");
        let close = label_rect(&mut h, "Close");
        assert!(
            down.max.y <= 240.0 && down.center().y > close.min.y && down.max.x <= close.min.x,
            "native={native}: at 320x240 the first key {down:?} is in the pane, on the action row left of {close:?}"
        );
        assert!(
            h.harness().query_by_label("leave field").is_none(),
            "native={native}: the last key elides at 320 wide"
        );

        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        let _pane = keyboard_fixture(&mut h, native, true);
        assert!(h.harness().query_by_label("leave field").is_none(), "native={native}: no keys, no footer");
    }
}

/// Stint 2032: the host-drawn strip over a plugin pane whose request waits for
/// the person's approval, at the smallest and a common pane size.
// layout-surface: src/ui/approval_wait.rs
// layout-states: A plugin pane whose request waits for approval, at 320x240 and 800x600
// layout-minimum: One row above the plugin view: title, the Cmd+I chips, then the request elided to the remaining width
#[test]
fn screenshot_plugin_waiting_on_approval() {
    use crate::broker::gate::{Admission, AdmitRequest, PermissionMonitor};
    for (width, height) in [(320.0, 240.0), (800.0, 600.0)] {
        let mut h = PlexiUiHarness::new_sized(width, height);
        let (_fixture, pane) = open_plugin_failure_fixture(&mut h, &[]);
        wait_for_plugin_label(&mut h, "Report ready (0)");
        let ws = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let admission = monitor.admit_plugin_capability(
            AdmitRequest {
                call_id: "waiting-shot",
                tool: "ai.query",
                input_json: r#"{"request":"waiting-shot"}"#,
                principal: &crate::broker::principal::Principal::plugin_in_pane(
                    "first-render-refusal",
                    pane,
                ),
                actor_scope: crate::broker::ActorScope::User,
                trust_origin: "host",
                workspace_root: ws.path(),
                context_id: h.with_app(|app| app.windows[app.active_window].context_id),
                package_id: "",
                instance_id: pane,
                target_type: crate::broker::TargetType::Capability,
            },
            &crate::broker::ask::Ask::capability("ai.query", None),
        );
        let Admission::Required { pending_request_id } = admission else {
            panic!("the request asks");
        };
        h.run_steps(3);
        assert!(h.harness().query_by_label("Waiting on you").is_some());
        h.save_screenshot(&evidence_png!(&format!("_{width}")))
            .expect("waiting strip");
        monitor
            .approve_pending(&pending_request_id, crate::broker::gate::ApprovalChoice::Deny)
            .unwrap();
        h.run_steps(3);
        assert!(h.harness().query_by_label("Waiting on you").is_none());
    }
}
