use super::*;
use crate::host::context::{Context, Window};
use crate::host::pane::{Pane, ViewPane, ViewRuntime};
use plexi_host_model::model::PaneId;

/// Write `routines.toml` into `root`'s workspace channel dir.
fn write_routines(root: &std::path::Path, body: &str) {
    let dir = root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&dir).expect("create channel dir");
    std::fs::write(dir.join("routines.toml"), body).expect("write routines.toml");
}

/// Point the harness's default context at `root` so `tick_scheduler`
/// loads routines from it, and give it a stable name.
fn root_default_context(h: &mut HostHarness, root: &std::path::Path) {
    let ctx = h.app.router.get_mut(0);
    ctx.root = root.to_path_buf();
    ctx.name = "main".to_string().into();
}

/// Insert a builtin view pane (rooted at `root`, never a real machine dir)
/// into `win_idx` and focus it, so `split_focused` has a split target.
fn add_focused_view_pane(h: &mut HostHarness, win_idx: usize, root: &std::path::Path) -> PaneId {
    let pane_id = h.app.host.alloc_pane_id();
    let pane = ViewPane {
        incarnation: Default::default(),
        pip_status: None,
        id: pane_id,
        runtime: ViewRuntime::Builtin(Box::new(crate::file_browser::FileBrowserView::new(
            root.to_path_buf(),
        ))),
        workspace_root: root.to_path_buf(),
        permissions: crate::app::permissions::PluginPermissions::builtin(),
        manifest_id: "test".to_string(),
        name: "Test App".to_string(),
        pane_group: None,
        linked_pane_id: None,
        overlay_replaced: None,
        agent: None,
        slots: std::collections::HashMap::new(),
        semantic_state: Default::default(),
    };
    let win = &mut h.app.windows[win_idx];
    win.panes
        .insert(pane_id, Pane::View(Box::new(pane)))
        .unwrap();
    let tile_id = win.tree.tiles.insert_pane(pane_id);
    if win.tree.root.is_none() {
        win.tree.root = Some(tile_id);
    }
    win.focused_pane = Some(tile_id);
    pane_id
}

/// Add a second context named `name` with its own window and a focused
/// pane, without going through the PTY-seeding production path. Returns
/// the new window's index.
fn add_secondary_context(h: &mut HostHarness, name: &str, root: &std::path::Path) -> usize {
    let ctx_id = h.app.next_window_id;
    h.app.next_window_id += 1;
    let win_id = h.app.next_window_id;
    h.app.next_window_id += 1;
    h.app.windows.push(Window {
        name: String::new(),
        path: root.to_path_buf(),
        tree: egui_tiles::Tree::empty("plexi"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: win_id,
        context_id: ctx_id,
        tree_history: Default::default(),
    });
    let win_idx = h.app.windows.len() - 1;
    add_focused_view_pane(h, win_idx, root);
    h.app.router.push(Context {
        name: name.to_string().into(),
        // Anchored beside (not at) the routines root: tick_scheduler
        // scans every context root, and this context must not load them.
        root: root.join("no-routines-anchor"),
        description: None,
        context_id: ctx_id,
        parent_id: None,
        depth: 0,
        parked: false,
    });
    win_idx
}

fn terminal_pane_ids(h: &HostHarness, win_idx: usize) -> Vec<PaneId> {
    h.app.windows[win_idx]
        .panes
        .iter()
        .filter_map(|(id, p)| p.as_terminal().map(|_| *id))
        .collect()
}

fn routine_notification_count(h: &HostHarness, needle: &str) -> usize {
    h.app
        .pending_notifications
        .iter()
        .filter(|n| n.title.contains(needle))
        .count()
}

/// Rewind a routine's last_fire so it is due again without sleeping.
fn rewind_last_fire(h: &mut HostHarness, name: &str, hours: i64) {
    for e in &mut h.app.scheduler.entries {
        if e.routine.name == name {
            e.last_fire = e
                .last_fire
                .map(|lf| lf - chrono::Duration::hours(hours))
                .or_else(|| Some(chrono::Local::now() - chrono::Duration::hours(hours)));
        }
    }
}

#[test]
fn routine_firing_experiment_gate_and_disabled_log() {
    const CHILD: &str = "PLEXI_ROUTINE_GATE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "testing::harness_tests::routine_firing::routine_firing_experiment_gate_and_disabled_log", "--nocapture"])
            .env(CHILD, "1").output().unwrap();
        assert!(
            output.status.success(),
            "child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let logs = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            logs.matches("scheduler: routines are disabled; routines.toml ignored")
                .count(),
            1,
            "{logs}"
        );
        return;
    }
    let logs = crate::testing::test_log::capture();
    let mut h = HostHarness::new();
    let root = tempfile::tempdir().unwrap();
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());
    write_routines(
        root.path(),
        "[[routine]]\nname = \"gate\"\ncommand = \"true\"\nschedule = \"every 2 hours\"\n",
    );
    let _disabled = crate::release::set_test_experiments(&[]);
    h.app.tick_scheduler();
    h.app.tick_scheduler();
    assert!(
        terminal_pane_ids(&h, 0).is_empty(),
        "disabled routines must not spawn a pane"
    );
    assert!(
        h.app.scheduler.entries.is_empty(),
        "disabled routines must not load"
    );
    let _enabled =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    h.app.config.core_only = Some(true);
    h.app.tick_scheduler();
    assert!(
        terminal_pane_ids(&h, 0).is_empty(),
        "core-only must not fire routines"
    );
    assert!(
        h.app.scheduler.entries.is_empty(),
        "core-only must not load routines"
    );
    h.app.config.core_only = Some(false);
    h.app.tick_scheduler();
    assert_eq!(
        terminal_pane_ids(&h, 0).len(),
        1,
        "enabled routine must fire"
    );
    for line in logs.lines() {
        eprintln!("{line}");
    }
}

#[test]
fn routine_fires_into_named_context_and_restores_focus() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());
    let work_root = tempfile::tempdir().expect("tempdir");
    let work_win = add_secondary_context(&mut h, "work", work_root.path());

    write_routines(
        root.path(),
        r#"
            [[routine]]
            name = "into-work"
            command = "true"
            schedule = "every 2 hours"
            context = "work"
        "#,
    );

    let active_ctx_before = h.app.router.active_idx();
    let active_win_before = h.app.active_window;
    let main_panes_before = h.app.windows[0].panes.len();
    assert!(terminal_pane_ids(&h, work_win).is_empty());

    h.app.tick_scheduler();

    assert_eq!(
        terminal_pane_ids(&h, work_win).len(),
        1,
        "routine pane must land in the named context's window"
    );
    assert_eq!(
        h.app.windows[0].panes.len(),
        main_panes_before,
        "active context must not receive the pane"
    );
    assert_eq!(h.app.router.active_idx(), active_ctx_before);
    assert_eq!(h.app.active_window, active_win_before);
}

/// `plexi routine run` parity (stint 0574): a spawn_pane request carrying
/// `context_name` lands in that context's window without touching the
/// active window — the same targeting `fire_routine` uses.
#[test]
fn spawn_pane_context_name_lands_in_named_context() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());
    let work_root = tempfile::tempdir().expect("tempdir");
    let work_win = add_secondary_context(&mut h, "work", work_root.path());

    let active_win_before = h.app.active_window;
    let main_panes_before = h.app.windows[0].panes.len();
    let response = crate::testing::reply::expect("ctx-name-spawn");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::SpawnPane {
            type_id: "terminal".to_string(),
            layout: Some("split_h".to_string()),
            args: vec!["true".to_string()],
            from_pane_id: None,
            request_id: None,
            response_file: Some(response.clone()),
            ephemeral: false,
            cwd: None,
            no_focus: false,
            path: None,
            workspace_root: None,
            target_context: None,
            context_name: Some("work".to_string()),
            name: None,
            agent: None,
            boot_timeout_secs: None,
            worktree: None,
            result_schema: None,
        },
    );

    let reply = crate::testing::reply::json(&response);
    let pane_id = reply["pane_id"]
        .as_u64()
        .expect("spawn must return pane_id");
    assert!(
        h.app.windows[work_win].panes.contains_key(&pane_id),
        "pane must land in the named context's window"
    );
    assert_eq!(
        h.app.windows[0].panes.len(),
        main_panes_before,
        "active context must not receive the pane"
    );
    assert_eq!(h.app.active_window, active_win_before);
}

/// A `context_name` naming no live context is a hard error back to the
/// caller — never a silent fallback into the active context.
#[test]
fn spawn_pane_unknown_context_name_errors() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());
    let panes_before = h.app.windows[0].panes.len();

    let response = crate::testing::reply::expect("ctx-name-missing");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::SpawnPane {
            type_id: "terminal".to_string(),
            layout: Some("split_h".to_string()),
            args: vec!["true".to_string()],
            from_pane_id: None,
            request_id: None,
            response_file: Some(response.clone()),
            ephemeral: false,
            cwd: None,
            no_focus: false,
            path: None,
            workspace_root: None,
            target_context: None,
            context_name: Some("ghost".to_string()),
            name: None,
            agent: None,
            boot_timeout_secs: None,
            worktree: None,
            result_schema: None,
        },
    );

    let reply = crate::testing::reply::json(&response);
    let err = reply["error"].as_str().expect("must reply with an error");
    assert!(err.contains("ghost"), "error must name the context: {err}");
    assert_eq!(
        h.app.windows[0].panes.len(),
        panes_before,
        "no pane may be spawned anywhere on a missing context"
    );
}

#[test]
fn routine_empty_context_fires_into_active_context() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());

    write_routines(
        root.path(),
        r#"
            [[routine]]
            name = "here"
            command = "true"
            schedule = "every 2 hours"
        "#,
    );

    h.app.tick_scheduler();
    assert_eq!(
        terminal_pane_ids(&h, 0).len(),
        1,
        "empty context field fires into the active context"
    );
}

#[test]
fn routine_missing_context_skips_notifies_once() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    h.app.notifications_enabled = true; // harness default is off
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());

    write_routines(
        root.path(),
        r#"
            [[routine]]
            name = "ghost-run"
            command = "true"
            schedule = "every 2 hours"
            context = "no-such-context"
        "#,
    );

    h.app.tick_scheduler();
    assert!(
        terminal_pane_ids(&h, 0).is_empty(),
        "missing context must not spawn a pane"
    );
    assert_eq!(
        routine_notification_count(&h, "ghost-run"),
        1,
        "missing context surfaces one notification"
    );

    // Still-missing on the next due tick: no duplicate notification.
    rewind_last_fire(&mut h, "ghost-run", 3);
    h.app.tick_scheduler();
    assert!(terminal_pane_ids(&h, 0).is_empty());
    assert_eq!(
        routine_notification_count(&h, "ghost-run"),
        1,
        "repeated observation of the same failure must not re-notify"
    );
}

#[test]
fn startup_does_not_stampede_with_persisted_last_fire() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());

    write_routines(
        root.path(),
        r#"
            [[routine]]
            name = "sync"
            command = "true"
            schedule = "every 2 hours"
        "#,
    );
    let state = format!(
        "[last_fire]\nsync = \"{}\"\n",
        chrono::Local::now().to_rfc3339()
    );
    std::fs::write(
        root.path()
            .join(crate::config::workspace_channel_dir())
            .join("routine-state.toml"),
        state,
    )
    .expect("write state");

    h.app.tick_scheduler();
    assert!(
        terminal_pane_ids(&h, 0).is_empty(),
        "a last_fire inside the interval must suppress the startup fire"
    );
}

#[test]
fn startup_fires_when_persisted_last_fire_is_stale_or_absent() {
    // Stale persisted state → fires once.
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());
    write_routines(
        root.path(),
        r#"
            [[routine]]
            name = "sync"
            command = "true"
            schedule = "every 2 hours"
        "#,
    );
    let stale = chrono::Local::now() - chrono::Duration::hours(5);
    std::fs::write(
        root.path()
            .join(crate::config::workspace_channel_dir())
            .join("routine-state.toml"),
        format!("[last_fire]\nsync = \"{}\"\n", stale.to_rfc3339()),
    )
    .expect("write state");
    h.app.tick_scheduler();
    assert_eq!(
        terminal_pane_ids(&h, 0).len(),
        1,
        "an overdue routine fires once on launch"
    );

    // No state at all → fires (today's first-run behavior).
    let mut h2 = HostHarness::new();
    let root2 = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h2, root2.path());
    add_focused_view_pane(&mut h2, 0, root2.path());
    write_routines(
        root2.path(),
        r#"
            [[routine]]
            name = "sync"
            command = "true"
            schedule = "every 2 hours"
        "#,
    );
    h2.app.tick_scheduler();
    assert_eq!(terminal_pane_ids(&h2, 0).len(), 1);
}

#[test]
fn overlap_guard_skips_streaks_and_reaps_on_close() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    h.app.notifications_enabled = true; // harness default is off
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());

    write_routines(
        root.path(),
        r#"
            [[routine]]
            name = "long-job"
            command = "true"
            schedule = "every 2 hours"
        "#,
    );

    h.app.tick_scheduler();
    let run_panes = terminal_pane_ids(&h, 0);
    assert_eq!(run_panes.len(), 1, "first tick fires");
    let run_pane = run_panes[0];
    assert_eq!(h.app.scheduler.live_run_count(), 1);

    // No state is faked here: a freshly spawned pane whose PTY child has
    // not exited IS a live run — liveness is pane-existence + !exited,
    // never the `activity` sampler (tester13, PR #2508: sampling read
    // exec-optimised ephemeral runs as finished and stacked panes).
    let last_fire_before_skip = h.app.scheduler.entries[0].last_fire;
    rewind_last_fire(&mut h, "long-job", 3);
    let rewound = h.app.scheduler.entries[0].last_fire;
    assert_ne!(last_fire_before_skip, rewound);

    h.app.tick_scheduler();
    assert_eq!(
        terminal_pane_ids(&h, 0).len(),
        1,
        "overlapping run must be skipped, not stacked"
    );
    assert_eq!(
        h.app.scheduler.entries[0].last_fire, rewound,
        "a skipped tick must NOT stamp last_fire"
    );
    assert_eq!(
        routine_notification_count(&h, "long-job"),
        1,
        "one notification per skip streak"
    );

    // Second skip in the same streak: no new notification.
    h.app.tick_scheduler();
    assert_eq!(routine_notification_count(&h, "long-job"), 1);

    // Close the run's pane → the reap hook must free the routine.
    h.app.close_pane_by_id(run_pane);
    assert_eq!(
        h.app.scheduler.live_run_count(),
        0,
        "closing the pane must reap the live-run record"
    );

    // Still due (last_fire untouched) → fires again on the next tick.
    h.app.tick_scheduler();
    assert_eq!(
        terminal_pane_ids(&h, 0).len(),
        1,
        "routine fires again after the previous run is reaped"
    );

    // A new run means a new streak: a fresh skip notifies again.
    rewind_last_fire(&mut h, "long-job", 3);
    h.app.tick_scheduler();
    assert_eq!(
        routine_notification_count(&h, "long-job"),
        2,
        "a new skip streak notifies once more"
    );
}

/// Regression guard for tester13's Bug 1 on PR #2508, at the exact spawn
/// shape that escaped the original 0575 suite: `ephemeral = true` passes
/// the bare command to the shell, zsh exec-optimises `zsh -c "sleep 30"`
/// into the sleep itself (no children, fg pgid == shell pid), so the
/// `activity` sampler never leaves `None`. Liveness keyed on that sampler
/// read the run as finished and stacked a pane every tick. Liveness must
/// come from pane-existence + !exited, so this pane — activity untouched,
/// exactly as a real idle-sampled host would see it — blocks the refire.
#[test]
fn ephemeral_bare_command_run_blocks_refire_without_activity_sample() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());

    write_routines(
        root.path(),
        r#"
            [[routine]]
            name = "eph"
            command = "sleep 30"
            schedule = "every 2 hours"
            ephemeral = true
        "#,
    );

    h.app.tick_scheduler();
    let panes = terminal_pane_ids(&h, 0);
    assert_eq!(panes.len(), 1, "first tick fires");
    let run_pane = panes[0];
    assert_eq!(
        h.app.windows[0]
            .panes
            .get(&run_pane)
            .and_then(|p| p.as_terminal())
            .expect("terminal")
            .activity,
        None,
        "precondition: the sampler has never seen this pane — the shape the bug lived in"
    );

    rewind_last_fire(&mut h, "eph", 3);
    h.app.tick_scheduler();
    assert_eq!(
        terminal_pane_ids(&h, 0).len(),
        1,
        "a live ephemeral run with no activity sample must skip, not stack"
    );
    assert_eq!(h.app.scheduler.live_run_count(), 1);
}

/// A non-ephemeral pane whose PTY child exited (shows "[process exited]"
/// but stays open until a keypress) is a finished run: the next due tick
/// reaps it and fires a fresh pane alongside it.
#[test]
fn nonephemeral_exited_shell_reaps_and_refires() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());

    write_routines(
        root.path(),
        r#"
            [[routine]]
            name = "keeper"
            command = "true"
            schedule = "every 2 hours"
        "#,
    );

    h.app.tick_scheduler();
    let panes = terminal_pane_ids(&h, 0);
    assert_eq!(panes.len(), 1, "first tick fires");
    let first_pane = panes[0];

    // The field PtyEvent::Exit sets when the PTY child dies.
    h.app.windows[0]
        .panes
        .get_mut(&first_pane)
        .and_then(|p| p.as_terminal_mut())
        .expect("terminal")
        .exited = true;

    rewind_last_fire(&mut h, "keeper", 3);
    h.app.tick_scheduler();
    let panes = terminal_pane_ids(&h, 0);
    assert_eq!(
        panes.len(),
        2,
        "an exited run must be reaped and the routine refired"
    );
    assert_eq!(
        h.app.scheduler.live_run_count(),
        1,
        "only the new run is registered"
    );
    let new_run = h
        .app
        .scheduler
        .live_run(root.path(), "keeper")
        .expect("new live run")
        .pane_id;
    assert_ne!(new_run, first_pane, "the live run is the fresh pane");
}

#[test]
fn ephemeral_routine_pane_closes_on_exit_and_nonephemeral_stays() {
    let mut h = HostHarness::new();
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Routines]);
    let root = tempfile::tempdir().expect("tempdir");
    root_default_context(&mut h, root.path());
    add_focused_view_pane(&mut h, 0, root.path());

    write_routines(
        root.path(),
        r#"
            [[routine]]
            name = "flash"
            command = "true"
            schedule = "every 2 hours"
            ephemeral = true

            [[routine]]
            name = "keeper"
            command = "true"
            schedule = "every 2 hours"
        "#,
    );

    h.app.tick_scheduler();
    assert_eq!(terminal_pane_ids(&h, 0).len(), 2, "both routines fire");

    // The ephemeral pane closes when `true` exits; the other stays. PTY
    // exit events are drained every frame, so pump frames until settled.
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(15));
    while terminal_pane_ids(&h, 0).len() > 1 && std::time::Instant::now() < deadline {
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        terminal_pane_ids(&h, 0).len(),
        1,
        "ephemeral routine pane must close when its command exits"
    );
    // Closing the ephemeral pane also reaped its live-run record.
    assert!(
        h.app.scheduler.live_run_count() <= 1,
        "ephemeral run must be reaped on close"
    );
}
