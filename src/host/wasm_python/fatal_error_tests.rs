//! Stint 1328: a plugin exception reaches `plugin check`, `view render` and the
//! live pane with the plugin's own file, line, exception type and message
//! first. Each headless test is one of the misuse probes the plugin gauntlet
//! ran; before the fix every one of them read
//! `plugin exited before responding`, then a CPython startup line, then the
//! real exception last, with `/app/` guest paths.

use std::path::Path;

use super::*;

const PRELUDE: &str = "from plexi_sdk import state\n\
from plexi_sdk.effects import SetTitle\n\
from plexi_sdk.ui import Badge, Column, Text\n\
def update(event):\n    return []\n";
const GOOD_INIT: &str = "def init(size, args):\n    return []\n";

fn launch_config(plugin_dir: &Path) -> PythonLaunchConfig {
    PythonLaunchConfig {
        plugin_id: "test.fatal-error".to_string(),
        plugin_dir: plugin_dir.to_path_buf(),
        entry: plugin_dir.join("main.py"),
        module_name: "main".to_string(),
        launch_args: Vec::new(),
        workspace_root: plugin_dir.to_path_buf(),
        capabilities: Vec::new(),
        declared_capabilities: Vec::new(),
        allowed_hosts: Vec::new(),
        theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
            .to_theme_map(),
        state_scopes: crate::host::state_scope::default_scopes(),
        state_format: crate::host::state_scope::StateFormat::Json,
        context_root: plugin_dir.to_path_buf(),
    }
}

fn launch_test_pane(plugin_dir: &Path) -> LivePythonPane {
    std::fs::write(
        plugin_dir.join("main.py"),
        format!("{PRELUDE}{GOOD_INIT}def view():\n    return Text(\"ok\")\n"),
    )
    .expect("write entry");
    LivePythonPane::launch_for_test(launch_config(plugin_dir)).expect("launch CPython WASM")
}

fn test_tree() -> Arc<PythonUiTree> {
    let tree = decode_python_ui_tree_value(&json!({
        "root": 0,
        "nodes": [{"id": 0, "key": "0", "data": {"type": "Text", "text": "ok"}}],
    }))
    .expect("decode test tree");
    Arc::new(tree)
}

#[test]
fn live_pane_drops_trees_for_unissued_frames() {
    let app = tempfile::tempdir().expect("plugin dir");
    let mut pane = launch_test_pane(app.path());
    let tree = test_tree();
    let logs = crate::testing::test_log::capture();

    for frame_id in 1..=1_024 {
        pane.handle_decoded_tree(Some(frame_id), Arc::clone(&tree));
    }

    assert_eq!(pane.pending_trees.len(), 0, "no frames have been issued");
    pane.frame_scheduler
        .poll_render(std::time::Instant::now())
        .expect("host render frame");
    pane.handle_decoded_tree(None, tree);
    assert!(
        pane.pending_trees.is_empty(),
        "tree arrived without a frame ID"
    );

    let drops: Vec<_> = logs
        .records()
        .into_iter()
        .filter(|(_, line)| line.contains("dropping CPython WASM tree"))
        .collect();
    assert_eq!(
        drops,
        vec![(
            log::Level::Info,
            "plugin::test.fatal-error: dropping CPython WASM tree for inactive frame Some(1)"
                .to_string(),
        )],
        "one info trace per burst names the plugin"
    );
}

#[test]
fn live_pane_commits_a_pending_tree_on_frame_done() {
    let app = tempfile::tempdir().expect("plugin dir");
    let mut pane = launch_test_pane(app.path());
    let frame_id = pane
        .frame_scheduler
        .poll_render(std::time::Instant::now())
        .expect("host render frame");
    let tree = test_tree();
    pane.handle_decoded_tree(Some(frame_id), Arc::clone(&tree));

    assert!(pane.pending_trees.contains_key(&frame_id));
    assert!(pane.tree.is_none());
    pane.handle_message(json!({"type": "frame_done", "frame_id": frame_id}));
    assert!(pane.pending_trees.is_empty());
    assert!(Arc::ptr_eq(
        pane.tree.as_ref().expect("committed tree"),
        &tree
    ));
    pane.handle_decoded_tree(Some(frame_id), tree);
    assert!(
        pane.pending_trees.is_empty(),
        "the frame is already complete"
    );
}

/// The text `plugin check` and `view render` print after their own label: the
/// `Display` of the error one headless frame returns.
fn headless_failure(main_py: &str, extra: &[(&str, &str)]) -> String {
    let app = tempfile::tempdir().expect("plugin dir");
    std::fs::write(app.path().join("main.py"), main_py).expect("write entry");
    for (relative, body) in extra {
        let path = app.path().join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
        std::fs::write(path, body).expect("write helper");
    }
    run_headless_frame(&launch_config(app.path()), (320.0, 240.0), None)
        .expect_err("the probe plugin must fail to render")
        .to_string()
}

fn line_of(source: &str, needle: &str) -> usize {
    source
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} not in fixture source"))
        + 1
}

fn assert_leads_with(report: &str, headline: &str) {
    assert_eq!(
        report.lines().next(),
        Some(headline),
        "the first line must be the plugin's own exception:\n{report}"
    );
    assert!(
        !report.contains("/app/"),
        "guest mount paths leaked:\n{report}"
    );
    assert!(
        !report.contains("platform dependent libraries"),
        "CPython startup noise leaked:\n{report}"
    );
    assert!(
        !report.contains("plugin exited before responding"),
        "a reported exception is not an unexplained death:\n{report}"
    );
}

#[test]
fn state_set_inside_view_leads_with_the_plugin_line() {
    let source =
        format!("{PRELUDE}{GOOD_INIT}def view():\n    state.set(\"last\", \"x\")\n    return Text(\"ok\")\n");
    let report = headless_failure(&source, &[]);
    assert_leads_with(
        &report,
        &format!(
            "plugin error in main.py:{} (view): RuntimeError: state.set() called inside view() \
             - return SetState from update() instead",
            line_of(&source, "state.set(")
        ),
    );
    assert!(
        report.contains("File \"main.py\", line"),
        "the traceback follows the headline with plugin-relative paths:\n{report}"
    );
}

#[test]
fn bad_badge_color_leads_with_the_helper_module_line() {
    let source = format!(
        "{PRELUDE}{GOOD_INIT}from plugin import ui as plugin_ui\n\
         def view():\n    return plugin_ui.build_view()\n"
    );
    let helper = "from plexi_sdk.ui import Badge, Column\n\
                  def build_view():\n    return Column(children=[\n        Badge(\"hi\", color=\"blue\"),\n    ])\n";
    let report = headless_failure(
        &source,
        &[("plugin/__init__.py", ""), ("plugin/ui.py", helper)],
    );
    let first = report.lines().next().unwrap_or_default();
    let expected_prefix = format!(
        "plugin error in plugin/ui.py:{} (view): ValueError: Badge color must be one of",
        line_of(helper, "Badge(\"hi\"")
    );
    assert!(first.starts_with(&expected_prefix), "{report}");
    assert!(first.contains("got 'blue'"), "{report}");
    assert_leads_with(&report, first);
}

#[test]
fn str_returned_from_view_names_the_type_and_the_fix() {
    let source = format!("{PRELUDE}{GOOD_INIT}def view():\n    return \"hello\"\n");
    let report = headless_failure(&source, &[]);
    assert_leads_with(
        &report,
        &format!(
            "plugin error in main.py:{} (view): TypeError: view() returned str, which is not a \
             component. Return exactly one plexi_sdk.ui component, for example \
             Column(children=[Text(...)]).",
            line_of(&source, "def view():")
        ),
    );
}

#[test]
fn init_without_parameters_names_the_expected_signature() {
    let source =
        format!("{PRELUDE}def init():\n    return []\ndef view():\n    return Text(\"ok\")\n");
    let report = headless_failure(&source, &[]);
    assert_leads_with(
        &report,
        &format!(
            "plugin error in main.py:{} (init): TypeError: init() is called as \
             `def init(size, args)`, but the plugin defines `def init()`. Change the definition \
             to `def init(size, args):`.",
            line_of(&source, "def init():")
        ),
    );
}

#[test]
fn effect_returned_from_view_leads_with_the_view() {
    let source = format!("{PRELUDE}{GOOD_INIT}def view():\n    return SetTitle(\"nope\")\n");
    let report = headless_failure(&source, &[]);
    assert_leads_with(
        &report,
        &format!(
            "plugin error in main.py:{} (view): TypeError: view() returned the effect SetTitle. \
             Effects are returned from update() or init(); view() returns exactly one component.",
            line_of(&source, "def view():")
        ),
    );
}

/// A guest that dies without reporting (here: the process is ended from under
/// the runtime) still takes the death path, with whatever it wrote to stderr
/// and without CPython's prefix warning.
#[test]
fn a_hard_crash_still_reports_an_unexplained_exit_with_stderr() {
    let report = headless_failure(
        "import os, sys\nsys.stderr.write('last words\\n')\nsys.stderr.flush()\nos._exit(3)\n",
        &[],
    );
    assert!(
        report.contains("plugin exited before responding"),
        "{report}"
    );
    assert!(report.contains("last words"), "{report}");
    assert!(
        !report.contains("platform dependent libraries"),
        "the guest's prefix is configured, so CPython has nothing to warn about:\n{report}"
    );
}

#[test]
fn live_pane_failure_leads_with_the_plugin_exception() {
    let app = tempfile::tempdir().expect("plugin dir");
    let source = format!(
        "{PRELUDE}def init(size, args):\n    raise ValueError(\"broken on purpose\")\n\
         def view():\n    return Text(\"ok\")\n"
    );
    std::fs::write(app.path().join("main.py"), &source).expect("write entry");
    let mut pane =
        LivePythonPane::launch_for_test(launch_config(app.path())).expect("launch CPython WASM");
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(60));
    while pane.error().is_none() && std::time::Instant::now() < deadline {
        pane.background_tick();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let expected = format!(
        "plugin error in main.py:{} (init): ValueError: broken on purpose",
        line_of(&source, "raise ValueError")
    );
    assert_eq!(pane.error(), Some(expected.as_str()));
    assert_eq!(pane.lifecycle(), ("failed", Some(expected.as_str())));
}

/// The report is final: a guest that keeps talking after `fatal_error` gets
/// nothing serviced, and cannot rewrite the failure the pane shows.
#[test]
fn live_pane_ignores_everything_after_the_first_fatal_error() {
    let app = tempfile::tempdir().expect("plugin dir");
    let mut pane = launch_test_pane(app.path());
    let frame_id = pane
        .frame_scheduler
        .poll_render(std::time::Instant::now())
        .expect("host render frame");
    pane.handle_decoded_tree(Some(frame_id), test_tree());
    assert!(pane.pending_trees.contains_key(&frame_id));
    let fatal = |message: &str| {
        json!({
            "type": "fatal_error",
            "phase": "view",
            "file": "main.py",
            "line": 3,
            "exception": "RuntimeError",
            "message": message,
            "traceback": "Traceback (most recent call last):\nRuntimeError\n",
        })
    };
    pane.handle_message(fatal("first"));
    let expected = "plugin error in main.py:3 (view): RuntimeError: first";
    assert_eq!(pane.error(), Some(expected));
    assert_eq!(pane.dropped_after_fatal, Some(0));
    assert!(pane.frame_scheduler.pending.is_empty());
    assert!(
        pane.pending_trees.is_empty(),
        "fatal_error abandons the pending tree"
    );

    pane.handle_decoded_tree(Some(frame_id), test_tree());
    assert!(pane.pending_trees.is_empty(), "tree sent after fatal_error");
    assert_eq!(pane.dropped_after_fatal, Some(1));

    pane.handle_message(fatal("second"));
    pane.handle_message(json!({"type": "log", "level": "info", "message": "still here"}));
    pane.handle_message(json!({"type": "ready", "sdk": "x", "features_used": []}));
    pane.handle_message(json!({"type": "set_title", "title": "forged"}));

    assert_eq!(
        pane.error(),
        Some(expected),
        "a later report must not replace the first"
    );
    assert!(
        !pane.ready,
        "a message after fatal_error must not be handled"
    );
    assert_eq!(pane.display_name(), "test.fatal-error");
    assert_eq!(pane.dropped_after_fatal, Some(5));
}

/// A hot reload starts a new guest, and the old guest's fatal report must not
/// mute it: the pane leaves the failed state and services messages again.
#[test]
fn relaunch_after_a_fatal_error_services_the_new_guest() {
    let app = tempfile::tempdir().expect("plugin dir");
    std::fs::write(
        app.path().join("main.py"),
        format!("{PRELUDE}{GOOD_INIT}def view():\n    return Text(\"ok\")\n"),
    )
    .expect("write entry");
    let mut pane =
        LivePythonPane::launch_for_test(launch_config(app.path())).expect("launch CPython WASM");
    pane.handle_message(json!({
        "type": "fatal_error",
        "phase": "view",
        "file": "main.py",
        "line": 3,
        "exception": "RuntimeError",
        "message": "first",
        "traceback": "Traceback (most recent call last):\nRuntimeError\n",
    }));
    pane.handle_message(json!({"type": "set_title", "title": "muted"}));
    assert!(pane.error().is_some());
    assert_eq!(pane.dropped_after_fatal, Some(1));
    assert_eq!(pane.display_name(), "test.fatal-error");

    pane.relaunch_for_test().expect("relaunch");

    assert_eq!(pane.error(), None);
    assert_eq!(pane.dropped_after_fatal, None);
    pane.handle_message(json!({"type": "set_title", "title": "healthy again"}));
    assert_eq!(pane.display_name(), "healthy again");
    assert_eq!(pane.dropped_after_fatal, None);
}

fn plugin_error(message: &str) -> Value {
    json!({
        "type": "plugin_error",
        "phase": "update",
        "file": "main.py",
        "line": 3,
        "exception": "ValueError",
        "message": message,
        "traceback": "Traceback (most recent call last):\nValueError\n",
    })
}

/// Stint 1900: an exception the plugin outlives goes to the strip, and the
/// pane keeps serving the guest.
#[test]
fn live_pane_keeps_running_after_a_plugin_error() {
    let app = tempfile::tempdir().expect("plugin dir");
    let mut pane = launch_test_pane(app.path());
    let frame_id = pane
        .frame_scheduler
        .poll_render(std::time::Instant::now())
        .expect("host render frame");
    pane.handle_decoded_tree(Some(frame_id), test_tree());

    pane.handle_message(plugin_error("bad row"));

    assert_eq!(pane.error(), None);
    assert_eq!(pane.dropped_after_fatal, None);
    let failure = pane.failures.latest.as_ref().expect("one notice");
    assert_eq!(
        failure.reason,
        "plugin error in main.py:3 (update): ValueError: bad row"
    );
    assert_eq!(failure.guest_message.as_deref(), Some("bad row"));
    assert!(failure.text.contains("Traceback"), "{}", failure.text);

    pane.handle_message(json!({"type": "frame_done", "frame_id": frame_id}));
    assert!(pane.tree.is_some(), "the frame in flight still commits");
    assert_eq!(pane.lifecycle(), ("running", None));
    pane.handle_message(json!({"type": "set_title", "title": "still serving"}));
    assert_eq!(pane.display_name(), "still serving");
    pane.handle_message(json!({"type": "schedule_render", "after_ms": 0}));
    assert!(pane
        .frame_scheduler
        .poll_render(std::time::Instant::now())
        .is_some());
}

#[test]
fn sixty_identical_plugin_errors_are_one_strip_and_a_bounded_log() {
    let app = tempfile::tempdir().expect("plugin dir");
    let mut pane = launch_test_pane(app.path());
    let logs = crate::testing::test_log::capture();
    for _ in 0..60 {
        pane.handle_message(plugin_error("every event"));
    }
    assert_eq!(pane.failures.latest.as_ref().map(|f| f.count), Some(60));
    assert_eq!(pane.error(), None);
    let records: Vec<_> = logs
        .records()
        .into_iter()
        .filter(|(level, _)| *level <= log::Level::Info)
        .collect();
    let survived = "plugin::test.fatal-error: keeps running after its own error";
    assert_eq!(
        records
            .iter()
            .filter(|(level, line)| *level == log::Level::Info && line == survived)
            .count(),
        1,
        "one info trace per strip: {records:?}"
    );
    let reports = records
        .iter()
        .filter(|(_, line)| line.contains("every event"))
        .count();
    // The first report, plus a repeat summary only if two seconds passed.
    assert!(reports <= 2, "{records:?}");
}

#[test]
fn a_malformed_plugin_error_is_reported_and_does_not_stop_the_plugin() {
    let app = tempfile::tempdir().expect("plugin dir");
    let mut pane = launch_test_pane(app.path());
    pane.handle_message(json!({"type": "plugin_error", "phase": "update"}));
    assert_eq!(pane.error(), None);
    let failure = pane.failures.latest.as_ref().expect("one notice");
    assert!(
        failure.reason.contains("malformed error report"),
        "{}",
        failure.reason
    );
}

fn reloaded_test_pane(plugin_dir: &Path) -> (LivePythonPane, u64) {
    let mut pane = launch_test_pane(plugin_dir);
    pane.handle_message(plugin_error("old guest"));
    pane.relaunch_for_test().expect("relaunch");
    assert!(pane.failures.latest.is_none(), "reload resets the strip");
    let frame_id = pane
        .frame_scheduler
        .poll_render(std::time::Instant::now())
        .expect("host render frame");
    (pane, frame_id)
}

fn commit_first_reloaded_frame(pane: &mut LivePythonPane, frame_id: u64) {
    pane.handle_decoded_tree(Some(frame_id), test_tree());
    pane.handle_message(json!({"type": "frame_done", "frame_id": frame_id}));
    assert!(!pane.failures.reloading);
    assert!(!pane.awaiting_reload_frame);
}

/// The first frame after a reload ends the reload; it does not answer for an
/// `update` that raised on the way to it, whatever the host refused meanwhile.
#[test]
fn a_plugin_error_before_the_first_reloaded_frame_stays_on_the_strip() {
    let app = tempfile::tempdir().expect("plugin dir");
    let (mut pane, frame_id) = reloaded_test_pane(app.path());
    let refuse = |pane: &mut LivePythonPane| {
        pane.failures
            .record("test.fatal-error", "still initializing", "refused");
    };
    refuse(&mut pane);
    pane.handle_message(plugin_error("new guest"));
    refuse(&mut pane);
    commit_first_reloaded_frame(&mut pane, frame_id);
    let failure = pane.failures.latest.as_ref().expect("the error stays");
    assert_eq!(
        (failure.guest_message.as_deref(), failure.count),
        (Some("new guest"), 1)
    );
}

/// What the host refused because the replacement was not ready is over once
/// it is.
#[test]
fn a_refusal_before_the_first_reloaded_frame_ends_with_the_reload() {
    let app = tempfile::tempdir().expect("plugin dir");
    let (mut pane, frame_id) = reloaded_test_pane(app.path());
    pane.failures
        .record("test.fatal-error", "still initializing", "refused");
    commit_first_reloaded_frame(&mut pane, frame_id);
    assert!(pane.failures.latest.is_none());
}

#[test]
fn an_error_dismissed_during_a_reload_does_not_come_back() {
    let app = tempfile::tempdir().expect("plugin dir");
    let (mut pane, frame_id) = reloaded_test_pane(app.path());
    pane.handle_message(plugin_error("new guest"));
    pane.failures.dismiss();
    commit_first_reloaded_frame(&mut pane, frame_id);
    assert!(pane.failures.latest.is_none());
}

/// `plugin check` and `view render` still fail on an error a live pane
/// outlives, whichever call raised it.
#[test]
fn headless_run_fails_on_an_update_that_raises() {
    let source = "from plexi_sdk.ui import Text\n\
        def init(size, args):\n    return []\n\
        def update(event):\n    raise ValueError(\"broken handler\")\n\
        def view():\n    return Text(\"ok\")\n";
    assert_leads_with(
        &headless_failure(source, &[]),
        "plugin error in main.py:5 (update): ValueError: broken handler",
    );
}

#[test]
fn headless_click_fails_on_the_handler_that_raises() {
    let app = tempfile::tempdir().expect("plugin dir");
    std::fs::write(
        app.path().join("main.py"),
        "from plexi_sdk.events import UiAction\n\
        from plexi_sdk.ui import Text\n\
        def init(size, args):\n    return []\n\
        def update(event):\n\
        \x20   if isinstance(event, UiAction) and event.handler_id == \"boom\":\n\
        \x20       raise ValueError(\"broken handler\")\n\
        \x20   return []\n\
        def view():\n    return Text(\"ok\")\n",
    )
    .expect("write entry");
    let handlers = ["fine".to_string(), "boom".to_string()];
    let (_, outcomes) = run_headless_ui_action_sequence(
        &launch_config(app.path()),
        (320.0, 240.0),
        None,
        &handlers,
    )
    .expect("the first frame renders");
    assert!(outcomes[0].1.is_ok());
    let error = outcomes[1].1.as_ref().expect_err("the click must fail");
    assert_leads_with(
        &error.to_string(),
        "plugin error in main.py:7 (update): ValueError: broken handler",
    );
}
