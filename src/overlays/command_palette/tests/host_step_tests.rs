use super::*;

#[test]
fn queued_command_without_focus_captures_first_pane() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    let win = &mut h.app.windows[0];
    let tile = win.tree.tiles.find_pane(&pane).unwrap();
    win.tree.root = Some(win.tree.tiles.insert_tab_tile(vec![tile]));
    win.focused_pane = None;
    h.app.queue_user_command("test", None);
    assert_eq!(h.app.pending_user_commands[0].source_tile, Some(tile));
}

#[test]
fn queued_command_keeps_origin_after_active_context_changes() {
    let mut h = crate::testing::HostHarness::new();
    let origin = h.add_test_pane();
    h.focus_pane(origin);
    let source_tile = h.app.windows[0].focused_pane;
    h.app.windows[0].zoomed_pane = source_tile;
    h.write_saved_command_fixture(
        "test",
        toml::Table::from_iter([
            ("run".into(), "echo queued-origin".into()),
            ("on_load".into(), "pane name QueuedOrigin".into()),
            ("split".into(), true.into()),
        ]),
    );
    h.app.queue_user_command("test", None);
    let other_root = tempfile::tempdir().unwrap();
    let mut context = h.app.router.active().clone();
    context.context_id += 100;
    context.root = other_root.path().into();
    h.app.windows.push(crate::host::context::Window {
        name: String::new(),
        path: context.root.clone(),
        tree: egui_tiles::Tree::empty("queued-other-window"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: source_tile,
        grid_x: 1,
        grid_y: 0,
        window_id: h.app.next_window_id,
        context_id: context.context_id,
        tree_history: Default::default(),
    });
    h.app.next_window_id += 1;
    h.app.router.push(context);
    h.app.router.set_active(1);
    h.app.active_window = 1;
    h.app.drain_pending_user_commands();
    assert_eq!(h.app.windows[0].zoomed_pane, None);
    assert_eq!(h.app.windows[1].zoomed_pane, source_tile);
    assert!(h.app.windows[1].panes.is_empty());
    assert!(h.app.windows[0].panes.values().any(|pane| {
        pane.as_terminal()
            .is_some_and(|pane| pane.name.as_deref() == Some("QueuedOrigin"))
    }));
    assert_eq!(h.app.active_window, 1);
    assert_eq!(h.app.router.active_idx(), 1);
}

/// The `worktree` saved command from stint 1957: a branch argument used
/// as the new pane's worktree and name.
fn run_worktree_command(h: &mut crate::testing::HostHarness, branch: &str) {
    h.write_saved_command_fixture(
        "worktree",
        toml::Table::from_iter([
            ("args".into(), vec!["branch"].into()),
            (
                "steps".into(),
                vec!["pane new --worktree $1 -n $1", "pane focus $1"].into(),
            ),
        ]),
    );
    h.app
        .queue_user_command_with_args("worktree", None, vec![branch.into()]);
    h.app.drain_pending_user_commands();
}

/// Stint 1957: a palette host step that fails reports its real result.
/// The step's answer travels the production reply path (there is no
/// other in a test build), so the run stops at step 1 with one `error`
/// record naming the step, the command it ran, its exit and why, and no
/// reply is dropped. Before the fix every host step's answer was dropped
/// in production and the step reported exit 0.
#[test]
fn a_failing_host_step_reports_its_real_result_through_the_production_reply_path() {
    let capture = crate::testing::test_log::capture();
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let panes_before = h.app.windows[0].panes.len();
    run_worktree_command(&mut h, "pee poo");
    // The branch name is refused by the checkout worker, a pass later.
    frames_until(&mut h, std::time::Duration::from_secs(10), |h| {
        h.app.user_command_runs.is_empty()
    });
    assert!(h.app.user_command_runs.is_empty(), "the run finished");
    assert_eq!(h.app.windows[0].panes.len(), panes_before, "no pane opened");
    let records = capture.records();
    let failures: Vec<&String> = records
        .iter()
        .filter(|(level, line)| {
            *level == log::Level::Error && line.starts_with("user_command: run failed")
        })
        .map(|(_, line)| line)
        .collect();
    assert_eq!(
        failures,
        [&"user_command: run failed name=\"worktree\" step=1/2 \
               rendered=\"pane new --worktree 'pee poo' -n 'pee poo'\" exit=1 \
               reason=\"'pee poo' is not a valid branch name: it contains a space.\""
            .to_string()],
        "{records:#?}"
    );
    assert!(
        !records
            .iter()
            .any(|(_, line)| line.contains("reply dropped")),
        "{records:#?}"
    );
}

/// Stint 1957: the failure sink raises one toast naming the step, the
/// command as it ran and the reason.
#[test]
fn a_failed_run_raises_one_toast() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    run_worktree_command(&mut h, "pee poo");
    // The branch name is refused by the checkout worker, a pass later.
    frames_until(&mut h, std::time::Duration::from_secs(10), |h| {
        h.app.user_command_runs.is_empty()
    });
    let failure = h
        .app
        .command_toasts
        .get("worktree")
        .expect("a failure toast");
    assert_eq!(
        failure,
        &crate::ui::command_toast::CommandFailure {
            run: failure.run,
            name: "worktree".into(),
            step: "1/2".into(),
            command: "pane new --worktree 'pee poo' -n 'pee poo'".into(),
            exit: 1,
            reason: "'pee poo' is not a valid branch name: it contains a space.".into(),
        }
    );
    assert!(
        h.app.command_toasts.finished("worktree").is_none(),
        "a failed run has no second toast (stint 1960)"
    );
    assert!(h.app.running_user_commands().is_empty());
}

/// Stint 1957: a successful `worktree feature/x` run ends on the new pane
/// with no failure toast and no `error` record; stint 1960 gives it the
/// finished toast instead.
#[test]
fn a_successful_worktree_run_ends_on_the_new_pane_with_a_finished_toast() {
    let mut h = crate::testing::HostHarness::new();
    init_workspace_repo(&h);
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let capture = crate::testing::test_log::capture();
    let branch = format!("feature/x-{}", std::process::id());
    run_worktree_command(&mut h, &branch);
    frames_until(&mut h, std::time::Duration::from_secs(60), |h| {
        h.app.user_command_runs.is_empty()
    });
    assert!(
        h.app.command_toasts.get("worktree").is_none(),
        "no failure toast on success"
    );
    assert_eq!(
        h.app
            .command_toasts
            .finished("worktree")
            .map(|done| done.summary.as_str()),
        Some("2 steps"),
        "one finished toast (stint 1960)"
    );
    let errors: Vec<_> = capture
        .records()
        .into_iter()
        .filter(|(level, _)| *level == log::Level::Error)
        .collect();
    assert!(errors.is_empty(), "{errors:#?}");
    let focused = h.app.focused_pane_id().expect("a focused pane");
    assert_ne!(focused, pane, "the run ends on the new pane");
    let created = h
        .app
        .pane_worktrees
        .get(&focused)
        .expect("the new pane owns its worktree");
    assert_eq!(created.branch, branch);
    h.app.close_pane_by_id(focused);
}

/// Run the saved shell command `name` with `steps` from the palette and
/// wait for it to finish.
fn run_shell_command(h: &mut crate::testing::HostHarness, name: &str, steps: Vec<&str>) {
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.write_saved_command_fixture(
        name,
        toml::Table::from_iter([("steps".into(), steps.into())]),
    );
    h.app.queue_user_command(name, None);
    h.app.drain_pending_user_commands();
    frames_until(h, std::time::Duration::from_secs(30), |h| {
        h.app.user_command_runs.is_empty()
    });
}

/// Stint 1973: a palette run of `echo hello` ends with a success toast
/// showing what it printed.
#[test]
fn a_run_that_prints_shows_its_output_in_the_finished_toast() {
    let mut h = crate::testing::HostHarness::new();
    run_shell_command(&mut h, "hello", vec!["echo hello"]);
    let finished = h
        .app
        .command_toasts
        .finished("hello")
        .expect("finished toast");
    assert_eq!(finished.output.as_deref(), Some("hello"));
    assert_eq!(finished.last_line(), Some("hello"));
}

/// Stint 1973: of several steps, the toast shows the last line of the
/// last step that printed anything, and keeps that step's whole output.
#[test]
fn a_multi_step_run_shows_the_last_line_of_the_last_step_that_printed() {
    let mut h = crate::testing::HostHarness::new();
    run_shell_command(
        &mut h,
        "steps",
        vec!["echo early", "printf 'one\\ntwo\\n\\n'", "true"],
    );
    let finished = h
        .app
        .command_toasts
        .finished("steps")
        .expect("finished toast");
    assert_eq!(finished.output.as_deref(), Some("one\ntwo"));
    assert_eq!(finished.last_line(), Some("two"));
}

/// Stint 1973: a run with no output shows the plain success state.
#[test]
fn a_run_with_no_output_shows_the_plain_finished_toast() {
    let mut h = crate::testing::HostHarness::new();
    run_shell_command(&mut h, "quiet", vec!["true", "printf '  \\n'"]);
    let finished = h
        .app
        .command_toasts
        .finished("quiet")
        .expect("finished toast");
    assert_eq!(finished.output, None);
    assert_eq!(finished.last_line(), None);
    assert_eq!(finished.summary, "2 steps");
}

/// A git repository with one commit at the harness workspace root.
fn init_workspace_repo(h: &crate::testing::HostHarness) {
    let root = h.workspace_root();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ][..],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }
}

/// Stint 1960: the palette's `worktree` run parks on its first step while
/// the checkout is prepared, instead of holding the logic pass: the pass
/// that started it returns with the run in flight and no new pane.
#[test]
fn a_worktree_run_waits_for_its_checkout_off_the_logic_pass() {
    let mut h = crate::testing::HostHarness::new();
    init_workspace_repo(&h);
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let before = h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>();
    let branch = format!("feature/parked-{}", std::process::id());
    run_worktree_command(&mut h, &branch);
    assert_eq!(h.app.user_command_runs.len(), 1, "the run is in flight");
    let running = h.app.running_user_commands();
    assert_eq!(
        running,
        [crate::ui::command_toast::CommandRunning {
            run: running[0].run,
            name: "worktree".into(),
            step: "1/2".into(),
            command: format!("pane new --worktree {branch} -n {branch}"),
        }],
        "the progress toast names the step it waits on"
    );
    assert_eq!(
        h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>(),
        before,
        "no pane before its checkout"
    );
    frames_until(&mut h, std::time::Duration::from_secs(60), |h| {
        h.app.user_command_runs.is_empty()
    });
    let focused = h.app.focused_pane_id().expect("a focused pane");
    assert_ne!(focused, pane, "the run ends on the new pane");
    assert_eq!(
        h.app
            .pane_worktrees
            .get(&focused)
            .map(|wt| wt.branch.as_str()),
        Some(branch.as_str())
    );
    h.app.close_pane_by_id(focused);
}

/// Stint 1957: a failed shell step keeps a bounded stderr tail, and its
/// last line is the failure's reason.
#[test]
fn a_failed_shell_step_reports_its_last_stderr_line() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    stepped_command(
        &mut h,
        vec![
            "echo noise >&2; echo 'disk is full' >&2; exit 3".into(),
            "pane name never".into(),
        ],
    );
    h.app.drain_pending_user_commands();
    frames_until(&mut h, std::time::Duration::from_secs(10), |h| {
        h.app.user_command_runs.is_empty()
    });
    let failure = h.app.command_toasts.get("slow").expect("a toast");
    assert_eq!((failure.step.as_str(), failure.exit), ("1/2", 3));
    assert_eq!(failure.reason, "disk is full");
}

/// Stint 1957: a palette-launched shell step carries this channel's
/// profile directory, as `plexi run` gives its commands.
#[test]
fn a_palette_shell_step_sees_the_channel_profile_dir() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("config-dir");
    stepped_command(
        &mut h,
        vec![format!(
            "printf %s \"$PLEXI_CONFIG_DIR\" > '{}'",
            file.display()
        )],
    );
    h.app.drain_pending_user_commands();
    frames_until(&mut h, std::time::Duration::from_secs(10), |h| {
        h.app.user_command_runs.is_empty()
    });
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        crate::config::config_dir().display().to_string()
    );
}

fn stepped_command(h: &mut crate::testing::HostHarness, steps: Vec<String>) {
    h.write_saved_command_fixture(
        "slow",
        toml::Table::from_iter([("steps".into(), steps.into())]),
    );
    h.app.queue_user_command("slow", None);
}

/// Run frames until `done` holds, failing after `limit`.
fn frames_until(
    h: &mut crate::testing::HostHarness,
    limit: std::time::Duration,
    mut done: impl FnMut(&crate::testing::HostHarness) -> bool,
) {
    let start = std::time::Instant::now();
    while !done(h) {
        assert!(
            start.elapsed() < limit,
            "condition not met within {limit:?}"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Two view panes side by side in window 0, the first focused.
fn side_by_side(h: &mut crate::testing::HostHarness) -> (u64, u64) {
    let a = h.add_test_pane();
    let b = h.add_test_pane();
    let window = &mut h.app.windows[0];
    let a_tile = window.tree.tiles.find_pane(&a).expect("a has a tile");
    let b_tile = window.tree.tiles.find_pane(&b).expect("b has a tile");
    let root = window
        .tree
        .tiles
        .insert_horizontal_tile(vec![a_tile, b_tile]);
    window.tree.root = Some(root);
    window.focused_pane = Some(a_tile);
    h.app.active_window = 0;
    (a, b)
}

fn view_title(h: &crate::testing::HostHarness, pane: u64) -> Option<String> {
    h.app
        .windows
        .iter()
        .find_map(|window| window.panes.get(&pane))
        .and_then(|pane| pane.as_view())
        .map(|view| view.name.clone())
}

/// Run saved command `name` with `steps` and `on_load` from the focused
/// pane, through the palette's runner, to its end.
fn run_steps_then_on_load(
    h: &mut crate::testing::HostHarness,
    steps: Vec<String>,
    on_load: Vec<String>,
) {
    h.write_saved_command_fixture(
        "follow",
        toml::Table::from_iter([
            ("steps".into(), steps.into()),
            ("on_load".into(), on_load.into()),
        ]),
    );
    h.app.queue_user_command("follow", None);
    h.app.drain_pending_user_commands();
    frames_until(h, std::time::Duration::from_secs(10), |h| {
        h.app.user_command_runs.is_empty() && h.app.pending_user_commands.is_empty()
    });
}

/// The boundary of which pane a saved command's steps act for, pinned in
/// one place (Ian, PR 3495 review 2). Main steps act for the invoking
/// pane throughout, as under `plexi run` and `PLEXI_PANE_ID`, so
/// `pane focus B` then `pane name Ready` names the invoker. The same two
/// steps in `on_load` name B: `on_load` follows the focus its own steps
/// move.
#[test]
fn main_steps_act_for_the_invoker_while_on_load_follows_the_focus_its_steps_move() {
    let steps = |b: u64| vec![format!("pane focus {b}"), "pane name Ready".to_string()];

    let mut main = crate::testing::HostHarness::new();
    let (a, b) = side_by_side(&mut main);
    run_steps_then_on_load(&mut main, steps(b), Vec::new());
    assert_eq!(main.app.focused_pane_id(), Some(b));
    assert_eq!(
        view_title(&main, a).as_deref(),
        Some("Ready"),
        "main steps name the invoker"
    );
    assert_ne!(view_title(&main, b).as_deref(), Some("Ready"));

    let mut on_load = crate::testing::HostHarness::new();
    let (a, b) = side_by_side(&mut on_load);
    run_steps_then_on_load(&mut on_load, vec!["pane name Start".into()], steps(b));
    assert_eq!(view_title(&on_load, a).as_deref(), Some("Start"));
    assert_eq!(
        view_title(&on_load, b).as_deref(),
        Some("Ready"),
        "on_load follows to b"
    );
}

/// Review 3 of PR 3495: an `on_load` step's own `--on-load` steps move
/// focus to C; when they finish, the enclosing `on_load` steps act for C
/// too, not for the pane the step opened.
#[test]
fn on_load_resumes_on_the_pane_its_nested_on_load_moved_focus_to() {
    let mut h = crate::testing::HostHarness::new();
    let (a, c) = side_by_side(&mut h);
    let before = open_panes(&h);
    run_steps_then_on_load(
        &mut h,
        vec!["pane name Start".into()],
        vec![
            format!("pane new --tab --on-load 'pane focus {c}'"),
            "pane name Ready".into(),
        ],
    );
    let opened = new_pane(&h, &before);
    assert!(
        h.app.command_toasts.get("follow").is_none(),
        "{:?}",
        h.app.command_toasts.get("follow")
    );
    assert_eq!(view_title(&h, a).as_deref(), Some("Start"));
    assert_eq!(view_title(&h, c).as_deref(), Some("Ready"));
    assert_ne!(pane_title(&h, opened).as_deref(), Some("Ready"));
}

fn pane_title(h: &crate::testing::HostHarness, pane: u64) -> Option<String> {
    match h
        .app
        .windows
        .iter()
        .find_map(|window| window.panes.get(&pane))?
    {
        crate::host::pane::Pane::Terminal(terminal) => terminal.name.clone(),
        crate::host::pane::Pane::View(view) => Some(view.name.clone()),
        crate::host::pane::Pane::Portal(_) => None,
    }
}

fn open_panes(h: &crate::testing::HostHarness) -> Vec<u64> {
    h.app
        .windows
        .iter()
        .flat_map(|window| window.panes.keys().copied())
        .collect()
}

/// Start saved command `boot` (`steps`, then `on_load` = `pane name
/// Ready`) from the focused terminal; returns that terminal and the
/// panes open before the run.
fn start_boot_run(h: &mut crate::testing::HostHarness, steps: Vec<String>) -> (u64, Vec<u64>) {
    let invoker = h.add_focused_terminal();
    let before = open_panes(h);
    h.write_saved_command_fixture(
        "boot",
        toml::Table::from_iter([
            ("steps".into(), steps.into()),
            ("on_load".into(), vec!["pane name Ready".to_string()].into()),
        ]),
    );
    h.app.queue_user_command("boot", None);
    h.app.drain_pending_user_commands();
    (invoker, before)
}

fn new_pane(h: &crate::testing::HostHarness, before: &[u64]) -> u64 {
    let opened: Vec<u64> = open_panes(h)
        .into_iter()
        .filter(|pane| !before.contains(pane))
        .collect();
    assert_eq!(opened.len(), 1, "the step opened one pane: {opened:?}");
    opened[0]
}

/// The agent's pane reports ready, and the run finishes.
fn boot_agent(h: &mut crate::testing::HostHarness, pane: u64) {
    assert_eq!(
        h.app.user_command_runs.len(),
        1,
        "the run waits for the boot"
    );
    h.inject_ipc(
        serde_json::from_value(serde_json::json!({
            "type": "set_agent_state", "pane_id": pane, "state": "idle",
            "agent": "test-agent", "event": "Stop"
        }))
        .unwrap(),
    );
    frames_until(h, std::time::Duration::from_secs(10), |h| {
        h.app.user_command_runs.is_empty()
    });
    assert!(
        h.app.command_toasts.get("boot").is_none(),
        "{:?}",
        h.app.command_toasts.get("boot")
    );
}

/// Review 2 of PR 3495: `pane new --agent` focuses the new pane when it
/// is sent and answers once the agent boots. A person focusing another
/// pane during the boot does not move the run: `on_load` names the
/// agent's pane.
#[test]
fn on_load_after_pane_new_agent_acts_for_the_agent_pane_whatever_is_focused_during_its_boot() {
    let mut h = crate::testing::HostHarness::new();
    crate::testing::HostHarness::write_agent_entry(&h.workspace_root(), "test-agent", "sleep 30");
    let (invoker, before) =
        start_boot_run(&mut h, vec!["pane new --tab --agent test-agent".into()]);
    let agent = new_pane(&h, &before);
    assert_eq!(h.app.focused_pane_id(), Some(agent));
    h.focus_pane(invoker);
    boot_agent(&mut h, agent);
    assert_eq!(pane_title(&h, agent).as_deref(), Some("Ready"));
    assert_ne!(pane_title(&h, invoker).as_deref(), Some("Ready"));
}

/// Review 2 of PR 3495, a recorded choice: an answer that arrives later
/// is followed when the pane it names holds focus then. So a person who
/// focuses a `--no-focus` agent pane during its boot makes the run
/// follow it, though the step itself never moved focus.
#[test]
fn a_person_focusing_a_no_focus_agent_pane_during_its_boot_makes_the_run_follow_it() {
    let mut h = crate::testing::HostHarness::new();
    crate::testing::HostHarness::write_agent_entry(&h.workspace_root(), "test-agent", "sleep 30");
    let (invoker, before) = start_boot_run(
        &mut h,
        vec!["pane new --tab --no-focus --agent test-agent".into()],
    );
    let agent = new_pane(&h, &before);
    assert_eq!(
        h.app.focused_pane_id(),
        Some(invoker),
        "--no-focus kept focus"
    );
    h.focus_pane(agent);
    boot_agent(&mut h, agent);
    assert_eq!(pane_title(&h, agent).as_deref(), Some("Ready"));
}

/// Run `boot` with one `pane new` step to its end; true when `on_load`
/// named the invoker.
fn on_load_named_the_invoker(step: &str) -> bool {
    let mut h = crate::testing::HostHarness::new();
    let (invoker, _) = start_boot_run(&mut h, vec![step.to_string()]);
    frames_until(&mut h, std::time::Duration::from_secs(10), |h| {
        h.app.user_command_runs.is_empty()
    });
    assert!(
        h.app.command_toasts.get("boot").is_none(),
        "{:?}",
        h.app.command_toasts.get("boot")
    );
    let named = pane_title(&h, invoker).as_deref() == Some("Ready");
    assert_eq!(named, h.app.focused_pane_id() == Some(invoker), "{step}");
    named
}

/// Review 2 of PR 3495: `pane new --no-focus` leaves the run on its
/// pane, so `on_load` acts for the invoker; without it a tab takes focus
/// and `on_load` follows. A split keeps focus on the pane it splits from
/// (`keep_focus` when the request names its origin, stint 1632), and a
/// saved command's split is from the invoking pane, so `on_load` stays
/// on the invoker there too, as on alpha.
#[test]
fn on_load_after_pane_new_stays_on_the_invoker_unless_the_new_pane_took_focus() {
    assert!(on_load_named_the_invoker("pane new --tab --no-focus"));
    assert!(!on_load_named_the_invoker("pane new --tab"));
    assert!(on_load_named_the_invoker("pane new --right"));
}

/// Review 2 of PR 3495: `pane focus --back` that lands in another window
/// is followed there: the next `on_load` step names the pane it landed
/// on, not the invoking window's focused pane.
#[test]
fn an_on_load_step_after_focus_history_across_windows_acts_where_it_landed() {
    let mut h = crate::testing::HostHarness::new();
    let (a, _b) = side_by_side(&mut h);
    let context_id = h.app.windows[0].context_id;
    let window_id = h.app.next_window_id;
    h.app.next_window_id += 1;
    h.app.windows.push(crate::host::context::Window {
        name: "right".into(),
        path: h.workspace_root(),
        tree: egui_tiles::Tree::empty("follow_right"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id,
        context_id,
        tree_history: Default::default(),
    });
    let (c_tile, c) = h.app.add_view_pane_in_window(1, "right");
    h.app.windows[1].focused_pane = Some(c_tile);
    assert!(h.app.pane_navigate(c), "focus moves to the other window");
    assert_eq!(h.app.focused_pane_id(), Some(c));
    run_steps_then_on_load(
        &mut h,
        vec!["pane name Start".into()],
        vec!["pane focus --back".into(), "pane name Ready".into()],
    );
    assert_eq!(h.app.focused_pane_id(), Some(a), "history went back to a");
    assert_eq!(view_title(&h, a).as_deref(), Some("Ready"));
    assert_ne!(view_title(&h, c).as_deref(), Some("Ready"));
}

/// Review 2 of PR 3495: closing the focused pane hands focus to its
/// neighbour, and a later `on_load` step acts for that neighbour.
#[test]
fn on_load_after_a_step_closes_the_focused_pane_acts_for_the_pane_focus_moved_to() {
    let mut h = crate::testing::HostHarness::new();
    let (a, b) = side_by_side(&mut h);
    run_steps_then_on_load(
        &mut h,
        vec![format!("pane focus {b}"), format!("pane close {b}")],
        vec!["pane name Ready".into()],
    );
    assert!(!h.app.windows[0].panes.contains_key(&b), "b closed");
    assert_eq!(h.app.focused_pane_id(), Some(a));
    assert!(
        h.app.command_toasts.get("follow").is_none(),
        "{:?}",
        h.app.command_toasts.get("follow")
    );
    assert_eq!(view_title(&h, a).as_deref(), Some("Ready"));
}

/// Stint 1625: a slow shell step must not hold App::logic. Frames keep
/// running while it waits, and the next step starts only after it exits.
#[test]
fn slow_shell_step_does_not_block_logic() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let second = dir.path().join("second");
    // Waits for the test to release it; gives up (exit 1) after ~5s so a
    // blocking host fails the timing assertion instead of hanging.
    let wait = format!(
        "i=0; while [ ! -e '{r}' ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; [ -e '{r}' ]",
        r = release.display()
    );
    stepped_command(
        &mut h,
        vec![wait, format!("printf ok > '{}'", second.display())],
    );
    let start = std::time::Instant::now();
    h.run_frames(1);
    assert!(
        start.elapsed() < std::time::Duration::from_millis(1500),
        "logic frame blocked on the shell step for {:?}",
        start.elapsed()
    );
    h.run_frames(5);
    assert!(!second.exists(), "step 2 started before step 1 exited");
    std::fs::write(&release, "").unwrap();
    frames_until(&mut h, std::time::Duration::from_secs(5), |_| {
        second.exists()
    });
}

/// Off-thread shell steps keep the saved-command contract: steps run in
/// order, a nested `pane new --on-load` finishes before the next step, and
/// the first failure stops the command.
#[test]
fn host_steps_keep_order_and_stop_at_failure() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let append = |tag: &str| format!("printf {tag} >> '{}'", log.display());
    stepped_command(
        &mut h,
        vec![
            format!("sleep 0.3; {}", append("a")),
            format!(
                "pane new --right --on-load \"sleep 0.2; {}\" --on-load \"{}\"",
                append("b"),
                append("c")
            ),
            append("d"),
            "exit 3".into(),
            append("e"),
        ],
    );
    h.run_frames(1);
    assert_eq!(h.app.user_command_runs.len(), 1, "run parks on step 1");
    frames_until(&mut h, std::time::Duration::from_secs(10), |h| {
        h.app.user_command_runs.is_empty()
    });
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "abcd");
}

#[test]
fn queued_command_closed_source_is_refused_before_steps() {
    for close_context in [false, true] {
        let mut h = crate::testing::HostHarness::new();
        let pane = h.add_test_pane();
        h.focus_pane(pane);
        h.app.notifications_enabled = true;
        let marker = h.workspace_root().join("should-not-run");
        h.write_saved_command_fixture(
            "test",
            toml::Table::from_iter([(
                "run".into(),
                format!("printf ran > '{}'", marker.display()).into(),
            )]),
        );
        h.app.queue_user_command("test", None);
        if close_context {
            h.app.router.get_mut(0).context_id += 100;
        } else {
            h.app.windows[0].take_pane(pane);
        }
        h.app.drain_pending_user_commands();
        assert!(!marker.exists(), "closed source must not execute steps");
        assert!(h
            .app
            .pending_notifications
            .iter()
            .any(|n| n.title == "Command 'test' not run"));
    }
}

#[test]
fn agent_mesh_gate_palette_admission_runs_in_logic() {
    for route in ["open", "start", "spawn"] {
        for from_key in [false, true] {
            let mut h = crate::testing::HostHarness::new();
            let _enabled =
                crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
            h.app.notifications_enabled = true;
            h.write_saved_command_fixture(
                "gate-test",
                toml::Table::from_iter([(
                    "steps".into(),
                    vec![
                        format!(
                            "agent {route} missing{}",
                            if route == "spawn" { " --task test" } else { "" }
                        ),
                        "pane new --right".into(),
                    ]
                    .into(),
                )]),
            );
            let before = h.pane_count();
            let logs = crate::testing::test_log::capture();
            if from_key {
                let ctx = h.app.ctx.clone();
                h.app.dispatch_host_action(
                    PaletteCommand::RunUserCommand("gate-test".into(), None),
                    &ctx,
                );
            } else {
                h.app.palette_workspace_root = Some(h.workspace_root().to_path_buf());
                h.app
                    .run_palette_selection(CommandRowId::Command(PaletteCommand::RunUserCommand(
                        "gate-test".into(),
                        Some(crate::cli::UserCommandScope::Workspace),
                    )));
            }
            assert!(
                !logs
                    .lines()
                    .iter()
                    .any(|line| line.starts_with("release_gate:")),
                "UI must not read admission config: {:?}",
                logs.lines()
            );
            assert!(h.app.pending_notifications.is_empty());
            // Admission observes the config at logic servicing, not selection.
            let _disabled = crate::release::set_test_experiments(&[]);
            h.hidden_frame();
            assert!(h
                .app
                .pending_notifications
                .iter()
                .any(|n| n.body.contains("experiments enable agent_mesh")));
            assert_eq!(h.pane_count(), before, "a denied step stops the command");
            assert_eq!(
                logs.lines()
                    .iter()
                    .filter(|line| line.starts_with("release_gate:"))
                    .count(),
                1
            );
            assert!(!logs
                .records()
                .iter()
                .any(|(level, line)| *level == log::Level::Warn && line.contains("agent_mesh")));
        }
    }
}

#[test]
fn saved_cli_step_reports_child_error_and_stops() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = crate::testing::HostHarness::new();
    let child = crate::config::config_dir().join("step-cli");
    std::fs::write(&child, "#!/bin/sh\necho 'no such pane' >&2\nexit 4\n").unwrap();
    std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();
    run_shell_command(&mut h, "lookup", vec!["pane info 42", "touch never"]);
    let failure = h.app.command_toasts.get("lookup").expect("failure toast");
    assert_eq!(
        (failure.step.as_str(), failure.exit, failure.reason.as_str()),
        ("1/2", 4, "no such pane")
    );
    assert!(!h.workspace_root().join("never").exists());
}

#[test]
fn saved_cli_step_refuses_injected_input_before_spawning() {
    for step in ["open test.md", "pane info 42"] {
        let mut h = crate::testing::HostHarness::new();
        let pane = h.add_test_pane();
        h.focus_pane(pane);
        stepped_command(&mut h, vec![step.into()]);
        h.app.pending_user_commands[0].input = InputOrigin::Synthetic(Some(pane));
        h.app.drain_pending_user_commands();
        assert!(h.app.user_command_runs.is_empty());
        let failure = h.app.command_toasts.get("slow").expect("failure toast");
        assert_eq!(
            failure.reason,
            "injected input cannot run a Plexi child process"
        );
    }
}

#[test]
fn saved_cli_step_preserves_explicit_anchor_and_literal_paths() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = crate::testing::HostHarness::new();
    let child = crate::config::config_dir().join("step-cli");
    std::fs::write(&child, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();
    run_shell_command(&mut h, "explicit", vec!["file open --from=42 -- --from"]);
    assert_eq!(
        h.app
            .command_toasts
            .finished("explicit")
            .unwrap()
            .output
            .as_deref(),
        Some("file\nopen\n--from=42\n--\n--from")
    );
    let (invoker, _) = side_by_side(&mut h);
    stepped_command(&mut h, vec!["file open -- --from".into()]);
    h.app.drain_pending_user_commands();
    frames_until(&mut h, std::time::Duration::from_secs(10), |h| {
        h.app.user_command_runs.is_empty()
    });
    assert_eq!(
        h.app.command_toasts.finished("slow").unwrap().output,
        Some(format!("file\nopen\n--from\n{invoker}\n--\n--from"))
    );
}
