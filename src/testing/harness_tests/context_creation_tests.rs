use super::*;

// -- First-boot context seeding (stint 0436) ------------------------------

/// Stint 0436: a fresh-profile boot must land in a live root terminal, not the
/// empty welcome screen. The real fix lives in `PlexiApp::new`'s Default branch,
/// but the harness bypasses `PlexiApp::new` — `new_for_test` hand-builds an empty
/// window 0 (no root pane, no focus), exactly the pre-seed first-boot shape. So
/// we drive the closest reachable seam: `seed_window_root_pane(0, ..)`, which is
/// precisely what the Default branch now calls on window 0.
#[test]
fn first_boot_seam_seeds_base_root_pane() {
    let mut h = HostHarness::new();
    // new_for_test starts window 0 empty — the old first-boot welcome state.
    assert!(
        h.app.windows[0].panes.is_empty(),
        "setup: window starts with no panes"
    );
    assert!(
        h.app.windows[0].tree.root.is_none(),
        "setup: window starts with no tree root"
    );
    assert_eq!(
        h.app.windows[0].focused_pane, None,
        "setup: window starts with no focused pane"
    );

    let cwd = std::env::temp_dir();
    let context = h.app.pane_context_env_for_window(0);
    let launch = h.app.desktop_terminal_launch(context, Some(cwd), None);
    if h.app.seed_window_root_pane(0, launch).is_none() {
        // No PTY in this env — the installer degrades to the welcome screen,
        // matching first boot's documented fallback. Nothing more to assert.
        return;
    }

    let win = &h.app.windows[0];
    assert_eq!(win.panes.len(), 1, "seeded window has exactly one pane");
    assert!(
        win.panes.values().all(|p| p.as_terminal().is_some()),
        "seeded root pane is a terminal"
    );
    assert!(win.tree.root.is_some(), "seeded window has a tree root");
    assert!(
        win.focused_pane.is_some(),
        "seeded window has a focused pane"
    );
}

/// The seeded first-boot window is identical in shape to a context created via
/// the new-context flow — both funnel through `seed_window_root_pane`, so a fresh
/// boot is indistinguishable from a manually created context.
#[test]
fn first_boot_shape_matches_new_context() {
    let mut h = HostHarness::new();
    let cwd = std::env::temp_dir();
    let context = h.app.pane_context_env_for_window(0);
    let launch = h.app.desktop_terminal_launch(context, Some(cwd), None);
    if h.app.seed_window_root_pane(0, launch).is_none() {
        return; // no PTY in this env
    }
    let boot_pane_count = h.app.windows[0].panes.len();
    let boot_has_root = h.app.windows[0].tree.root.is_some();
    let boot_has_focus = h.app.windows[0].focused_pane.is_some();

    h.app
        .new_context(crate::broker::pane_authority::GrantSource::DesktopInput);
    if h.app.router.len() == 1 {
        return; // new_context degraded (no PTY) — nothing to compare
    }
    let new_idx = h.app.active_window;
    let ctx = &h.app.windows[new_idx];
    assert_eq!(
        ctx.panes.len(),
        boot_pane_count,
        "new-context window has the same pane count as first boot"
    );
    assert_eq!(
        ctx.tree.root.is_some(),
        boot_has_root,
        "new-context window has a tree root iff first boot does"
    );
    assert_eq!(
        ctx.focused_pane.is_some(),
        boot_has_focus,
        "new-context window has a focused pane iff first boot does"
    );
    assert!(
        ctx.panes.values().all(|p| p.as_terminal().is_some()),
        "new-context root pane is a terminal"
    );
}

/// Harness whose root pane is seeded in the harness workspace (never the
/// machine's temp dir), plus an empty directory and a project directory
/// carrying anchor workspace defaults: the inputs both new-context tests use.
fn new_context_fixture() -> (HostHarness, tempfile::TempDir, tempfile::TempDir) {
    let mut h = HostHarness::new();
    let root = h.workspace_root();
    let context0 = h.app.pane_context_env_for_window(0);
    let launch = h.app.desktop_terminal_launch(context0, Some(root), None);
    h.app
        .seed_window_root_pane(0, launch)
        .expect("PTY and shell must be available for the new-context root pane");
    let empty_dir = tempfile::tempdir().expect("create empty tempdir");
    let project_dir = tempfile::tempdir().expect("create project tempdir");
    let plexi_dir = project_dir
        .path()
        .join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&plexi_dir).expect("create channel dir");
    std::fs::write(
        plexi_dir.join("workspace.toml"),
        r#"id = "anchor-id"

[context]
name = "anchor-project"
description = "test anchor project"
"#,
    )
    .expect("write workspace.toml");
    (h, empty_dir, project_dir)
}

/// Stint 1008: every new-context path records a stage timing for the context
/// it created (empty directory, existing project, standalone), with nonzero
/// pane-spawn and total durations, and leaves the first-boot window shape.
/// Wall-clock relations live in `perf_gate_new_context_latency`.
#[test]
fn new_context_initialization_records_stage_timing() {
    let (mut h, empty_dir, project_dir) = new_context_fixture();
    assert_eq!(h.app.router.len(), 1);

    let check = |h: &mut HostHarness, kind: crate::pane_ops::NewContextKind, contexts: usize| {
        assert_eq!(h.app.router.len(), contexts);
        let active = h.app.router.active().clone();
        let window = &h.app.windows[h.app.active_window];
        assert_eq!(window.context_id, active.context_id);
        assert_eq!(window.panes.len(), 1);
        assert!(window.tree.root.is_some());
        assert!(window.focused_pane.is_some());
        let timing = h
            .app
            .last_new_context_timing
            .clone()
            .expect("every new-context path records stage timing");
        assert_eq!(timing.context_id, active.context_id);
        assert_eq!(timing.kind, kind);
        assert!(timing.pane_spawn > std::time::Duration::ZERO);
        assert!(timing.total >= timing.pane_spawn);
        h.run_frames(1);
        active
    };

    h.app.new_context_at_path(
        empty_dir.path().to_path_buf(),
        crate::broker::pane_authority::GrantSource::DesktopInput,
    );
    check(&mut h, crate::pane_ops::NewContextKind::AtPath, 2);

    h.app.new_context_at_path(
        project_dir.path().to_path_buf(),
        crate::broker::pane_authority::GrantSource::DesktopInput,
    );
    let project = check(&mut h, crate::pane_ops::NewContextKind::AtPath, 3);
    assert_eq!(project.name.displayed(), "anchor-project");
    assert_eq!(project.description.as_deref(), Some("test anchor project"));

    h.app
        .new_context(crate::broker::pane_authority::GrantSource::DesktopInput);
    check(&mut h, crate::pane_ops::NewContextKind::Empty, 4);
}

/// Stint 1008: new-context latency, cold and warm, for an empty directory and
/// an existing project, plus login-shell start-up. Recorded totals must stay
/// within the host's own measured elapsed time; samples print as `[BENCH]`.
#[test]
#[ignore = "perf-gate: wall-clock stage timings; run on a quiet machine"]
fn perf_gate_new_context_latency() {
    let (mut h, empty_dir, project_dir) = new_context_fixture();
    let channel_dir = crate::config::workspace_channel_dir();

    for (label, dir) in [("Empty", &empty_dir), ("Project", &project_dir)] {
        let start = std::time::Instant::now();
        h.app.new_context_at_path(
            dir.path().to_path_buf(),
            crate::broker::pane_authority::GrantSource::DesktopInput,
        );
        let host_elapsed = start.elapsed();
        let timing = h
            .app
            .last_new_context_timing
            .clone()
            .expect("new_context_at_path must record stage timing");
        assert!(timing.total <= host_elapsed + std::time::Duration::from_millis(50));
        let paint_start = std::time::Instant::now();
        h.run_frames(1);
        let first_paint = paint_start.elapsed();
        let save_start = std::time::Instant::now();
        h.app.save_workspace_now();
        eprintln!(
            "[BENCH] Cold {label}: total={:?} id_resolve={:?} pane_spawn={:?} router_register={:?} first_paint={first_paint:?} save={:?}",
            timing.total,
            timing.id_resolve,
            timing.pane_spawn,
            timing.router_register,
            save_start.elapsed(),
        );
    }

    // --- Warm Phase: Repeated iterations to measure warm latency distribution ---
    #[derive(Debug, Clone, Copy)]
    struct WarmMeasurement {
        total: std::time::Duration,
        id_resolve: std::time::Duration,
        pane_spawn: std::time::Duration,
        router_register: std::time::Duration,
        first_paint: std::time::Duration,
        save: std::time::Duration,
    }

    let mut warm_empty = Vec::new();
    let mut warm_project = Vec::new();

    for i in 0..5 {
        let warm_empty_sub = tempfile::tempdir().expect("create warm empty tempdir");
        h.app.new_context_at_path(
            warm_empty_sub.path().to_path_buf(),
            crate::broker::pane_authority::GrantSource::DesktopInput,
        );
        let t_empty = h
            .app
            .last_new_context_timing
            .as_ref()
            .expect("warm empty must record timing");
        assert_eq!(t_empty.kind, crate::pane_ops::NewContextKind::AtPath);
        let t_empty = t_empty.clone();
        let paint_start = std::time::Instant::now();
        h.run_frames(1);
        let first_paint = paint_start.elapsed();
        let save_start = std::time::Instant::now();
        h.app.save_workspace_now();
        let save = save_start.elapsed();
        let empty_measurement = WarmMeasurement {
            total: t_empty.total,
            id_resolve: t_empty.id_resolve,
            pane_spawn: t_empty.pane_spawn,
            router_register: t_empty.router_register,
            first_paint,
            save,
        };
        assert!(empty_measurement.total > std::time::Duration::ZERO);
        assert!(empty_measurement.id_resolve > std::time::Duration::ZERO);
        assert!(empty_measurement.pane_spawn > std::time::Duration::ZERO);
        assert!(empty_measurement.router_register > std::time::Duration::ZERO);
        assert!(empty_measurement.first_paint > std::time::Duration::ZERO);
        assert!(empty_measurement.save > std::time::Duration::ZERO);
        eprintln!(
            "[BENCH] Warm Empty iteration={i}: total={:?} id_resolve={:?} pane_spawn={:?} router_register={:?} first_paint={:?} save={:?}",
            empty_measurement.total,
            empty_measurement.id_resolve,
            empty_measurement.pane_spawn,
            empty_measurement.router_register,
            empty_measurement.first_paint,
            empty_measurement.save,
        );
        warm_empty.push(empty_measurement);

        let warm_project_sub = tempfile::tempdir().expect("create warm project tempdir");
        let sub_plexi = warm_project_sub.path().join(&channel_dir);
        std::fs::create_dir_all(&sub_plexi).expect("create sub channel dir");
        std::fs::write(
            sub_plexi.join("workspace.toml"),
            format!("id = \"warm-{i}\"\n\n[context]\nname = \"warm-{i}\"\n"),
        )
        .expect("write sub workspace.toml");
        h.app.new_context_at_path(
            warm_project_sub.path().to_path_buf(),
            crate::broker::pane_authority::GrantSource::DesktopInput,
        );
        let t_proj = h
            .app
            .last_new_context_timing
            .as_ref()
            .expect("warm project must record timing");
        assert_eq!(t_proj.kind, crate::pane_ops::NewContextKind::AtPath);
        let t_proj = t_proj.clone();
        let paint_start = std::time::Instant::now();
        h.run_frames(1);
        let first_paint = paint_start.elapsed();
        let save_start = std::time::Instant::now();
        h.app.save_workspace_now();
        let save = save_start.elapsed();
        let project_measurement = WarmMeasurement {
            total: t_proj.total,
            id_resolve: t_proj.id_resolve,
            pane_spawn: t_proj.pane_spawn,
            router_register: t_proj.router_register,
            first_paint,
            save,
        };
        assert!(project_measurement.total > std::time::Duration::ZERO);
        assert!(project_measurement.id_resolve > std::time::Duration::ZERO);
        assert!(project_measurement.pane_spawn > std::time::Duration::ZERO);
        assert!(project_measurement.router_register > std::time::Duration::ZERO);
        assert!(project_measurement.first_paint > std::time::Duration::ZERO);
        assert!(project_measurement.save > std::time::Duration::ZERO);
        eprintln!(
            "[BENCH] Warm Project iteration={i}: total={:?} id_resolve={:?} pane_spawn={:?} router_register={:?} first_paint={:?} save={:?}",
            project_measurement.total,
            project_measurement.id_resolve,
            project_measurement.pane_spawn,
            project_measurement.router_register,
            project_measurement.first_paint,
            project_measurement.save,
        );
        warm_project.push(project_measurement);
    }

    assert_eq!(warm_empty.len(), 5);
    assert_eq!(warm_project.len(), 5);
    let avg = |values: &[WarmMeasurement], f: fn(&WarmMeasurement) -> std::time::Duration| {
        values.iter().map(f).sum::<std::time::Duration>() / values.len() as u32
    };
    let min = |values: &[WarmMeasurement], f: fn(&WarmMeasurement) -> std::time::Duration| {
        values.iter().map(f).min().expect("five warm samples")
    };
    let max = |values: &[WarmMeasurement], f: fn(&WarmMeasurement) -> std::time::Duration| {
        values.iter().map(f).max().expect("five warm samples")
    };
    eprintln!(
        "[BENCH] Warm Empty (n=5): total avg={:?} min={:?} max={:?}; id_resolve avg={:?} min={:?} max={:?}; pane_spawn avg={:?} min={:?} max={:?}; router_register avg={:?} min={:?} max={:?}; first_paint avg={:?} min={:?} max={:?}; save avg={:?} min={:?} max={:?}",
        avg(&warm_empty, |m| m.total), min(&warm_empty, |m| m.total), max(&warm_empty, |m| m.total),
        avg(&warm_empty, |m| m.id_resolve), min(&warm_empty, |m| m.id_resolve), max(&warm_empty, |m| m.id_resolve),
        avg(&warm_empty, |m| m.pane_spawn), min(&warm_empty, |m| m.pane_spawn), max(&warm_empty, |m| m.pane_spawn),
        avg(&warm_empty, |m| m.router_register), min(&warm_empty, |m| m.router_register), max(&warm_empty, |m| m.router_register),
        avg(&warm_empty, |m| m.first_paint), min(&warm_empty, |m| m.first_paint), max(&warm_empty, |m| m.first_paint),
        avg(&warm_empty, |m| m.save), min(&warm_empty, |m| m.save), max(&warm_empty, |m| m.save),
    );
    eprintln!(
        "[BENCH] Warm Project (n=5): total avg={:?} min={:?} max={:?}; id_resolve avg={:?} min={:?} max={:?}; pane_spawn avg={:?} min={:?} max={:?}; router_register avg={:?} min={:?} max={:?}; first_paint avg={:?} min={:?} max={:?}; save avg={:?} min={:?} max={:?}",
        avg(&warm_project, |m| m.total), min(&warm_project, |m| m.total), max(&warm_project, |m| m.total),
        avg(&warm_project, |m| m.id_resolve), min(&warm_project, |m| m.id_resolve), max(&warm_project, |m| m.id_resolve),
        avg(&warm_project, |m| m.pane_spawn), min(&warm_project, |m| m.pane_spawn), max(&warm_project, |m| m.pane_spawn),
        avg(&warm_project, |m| m.router_register), min(&warm_project, |m| m.router_register), max(&warm_project, |m| m.router_register),
        avg(&warm_project, |m| m.first_paint), min(&warm_project, |m| m.first_paint), max(&warm_project, |m| m.first_paint),
        avg(&warm_project, |m| m.save), min(&warm_project, |m| m.save), max(&warm_project, |m| m.save),
    );

    let mut shell_startup = Vec::new();
    for _ in 0..5 {
        let start = std::time::Instant::now();
        let shell = crate::host::shell::detect_shell();
        let output = crate::host::env::run_login_shell_probe(
            &shell,
            &["-l", "-i", "-c", "printf '__PLEXI_SHELL_READY__\\n'"],
            crate::host::env::LOGIN_SHELL_PROBE_LIMIT,
            &crate::host::env::vars(),
            None,
        )
        .expect("login shell probe must exit 0 for latency measurement");
        let elapsed = start.elapsed();
        assert!(String::from_utf8_lossy(&output.stdout).contains("__PLEXI_SHELL_READY__"));
        shell_startup.push(elapsed);
    }
    eprintln!(
        "[BENCH] Shell login-to-first-output (n=5): avg={:?} min={:?} max={:?}",
        shell_startup.iter().sum::<std::time::Duration>() / shell_startup.len() as u32,
        shell_startup.iter().min().expect("five shell samples"),
        shell_startup.iter().max().expect("five shell samples"),
    );
}
