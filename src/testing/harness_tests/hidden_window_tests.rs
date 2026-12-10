use super::*;

// -- Hidden-window IPC servicing (stint 0505 fix round 3) -----------------

/// Regression guard for the occluded-host IPC wedge: eframe skips `App::ui`
/// entirely while the window is hidden (minimized or fully occluded by other
/// windows) and runs logic-only passes instead. Every external drain lived in
/// `ui`, so a fully covered host serviced no pane IPC at all — wakes fired,
/// passes ran, and queued commands (including `plexi host stop`'s Shutdown)
/// sat until the window was next uncovered. External servicing must complete
/// on hidden passes alone.
#[test]
fn pane_ipc_serviced_while_window_hidden() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.run_frames(1);

    let list_file = crate::testing::reply::expect("hidden-pane-list");
    h.inject_ipc(HostRequest::ListPanes {
        response_file: list_file.clone(),
        context_id: None,
    });
    h.run_hidden_frames(1);

    let list = crate::testing::reply::read_to_string(&list_file)
        .expect("pane list must be serviced on a hidden (logic-only) pass");
    let list: serde_json::Value = serde_json::from_str(&list).expect("valid JSON response");
    assert!(
        list.as_array()
            .expect("pane list array")
            .iter()
            .any(|entry| entry["id"].as_u64() == Some(pane)),
        "hidden-pass pane list must include the open pane"
    );
}

/// Stint 0688: a view pane's outbound commands are external-client servicing,
/// not rendering. `drain_all_view_commands` and the command execution it feeds
/// lived in `App::ui`, so a minimized or fully occluded host executed no plugin
/// command at all — every assistant tool call, notification, and host request
/// from every runtime sat queued until the window was uncovered. They now run
/// from `App::logic` via `service_view_commands`; this pins that they complete
/// on hidden passes alone.
#[test]
fn plugin_commands_execute_while_window_hidden() {
    let mut h = HostHarness::new();
    // The harness boots with notifications off; this test uses one as the
    // observable side effect of a command actually executing.
    h.app.notifications_enabled = true;
    let pane = h.add_assistant_pane();
    h.run_frames(1);
    assert!(
        h.app.pending_notifications.is_empty(),
        "no notification should be queued before the plugin emits one"
    );

    h.assistant_mut(pane).pending_commands.push(
        crate::app::view_trait::ViewCommand::ShowNotification {
            notify_id: "hidden-pass-notify".to_string(),
            sender_pane_id: pane,
            source_context_id: 0,
            title: "hidden".to_string(),
            body: "emitted while the window is covered".to_string(),
            kind: Default::default(),
            options: Vec::new(),
            input_prompt: None,
            required: false,
            scope: plexi_protocol::NotifyScope::Global,
            image_inline: None,
            image_pipe_id: None,
            timeout_secs: None,
            on_dismiss: None,
        },
    );

    h.run_hidden_frames(1);

    assert!(
        h.app
            .pending_notifications
            .iter()
            .any(|notification| notification.notify_id == "hidden-pass-notify"),
        "a plugin command queued while the window is hidden must be drained and \
         executed on a logic-only pass — eframe never calls ui for a covered window"
    );
}

/// MCP delivery must complete on hidden (logic-only) passes — stint 0382 fix
/// round. Both directions of the MCP bridge lived only in the paint path
/// (`LivePythonPane::ui` → `drain_runtime`), so an idle or occluded pane never
/// moved server lines into the guest nor dispatched the guest's own requests:
/// a healthy real server's handshake reply sat undelivered for 88 s and was
/// then killed by the bridge's 90 s deadline, while polling `plexi pane state`
/// (which forces paints) made the identical setup succeed in 3 s. The fix
/// services Python pane runtimes from `App::logic`
/// (`service_python_pane_runtimes`); this drives a real probe plugin and a real
/// server process through `hidden_frame` passes alone and requires the reply
/// to land with `App::ui` never running.
#[cfg(unix)]
#[test]
fn mcp_reply_reaches_guest_while_window_hidden() {
    // stint 0751: mcp.client is beta-gated; this test exercises the real
    // spawn path, so it must run at a tier where the gate is open. An
    // isolated profile dir keeps its `mcp_servers.toml` from colliding with
    // the beta-tier sibling tests below (all writing `config_dir()`).
    let _channel = crate::config::set_test_channel("beta");
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::McpClient]);
    let profile_dir = tempfile::tempdir().expect("profile dir");
    let _profile = crate::config::set_test_profile_dir(profile_dir.path().to_path_buf());
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();

    // A real server process: answers the probe's one request after a delay
    // long enough that the reply arrives only once the window is hidden.
    let server = tmp.path().join("probe-server.sh");
    std::fs::write(
        &server,
        "#!/bin/sh\nIFS= read -r line\nsleep 1\nprintf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\\n'\nexec sleep 300\n",
    )
    .expect("write probe server");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755))
            .expect("chmod probe server");
    }
    let config_dir = crate::config::config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("mcp_servers.toml"),
        format!("[servers.probe]\ncommand = \"{}\"\n", server.display()),
    )
    .expect("write mcp_servers.toml");

    let pane_id = h.launch_dev_view_without_render("mcp-hidden-probe");
    python_runtime_mut(&mut h, pane_id).remember_declared_for_test();

    // `display_name` surfaces the guest's `set_title` (falling back to the
    // plugin id before the first one lands) — host-side state updated on
    // logic-only passes, observable with no paint.
    let python_title = |h: &HostHarness| -> Option<String> {
        h.app.windows[h.app.active_window]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .and_then(|pane| match &pane.runtime {
                ViewRuntime::Python(p) => Some(p.display_name()),
                _ => None,
            })
    };

    // Visible frames only for startup: init → mcp_connect → mcp_connected →
    // the probe sends its request and reports "sent".
    let start = std::time::Instant::now();
    loop {
        h.run_frames(1);
        let title = python_title(&h);
        if title.as_deref() == Some("mcp-probe:sent") {
            break;
        }
        assert!(
            !matches!(title.as_deref(), Some(t) if t.starts_with("mcp-probe:error") || t.starts_with("mcp-probe:closed")),
            "probe failed during setup: {title:?}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "probe did not reach the sent phase in time (last title: {title:?})"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    // From here the window is hidden: logic-only passes. The server's reply
    // (due in ~1 s) must still reach the guest, and the guest's set_title must
    // still reach the host — with `App::ui` never running.
    let start = std::time::Instant::now();
    loop {
        h.run_hidden_frames(1);
        let title = python_title(&h);
        if title.as_deref() == Some("mcp-probe:reply") {
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "MCP reply must be delivered on hidden (logic-only) passes alone (last title: {title:?})"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

// -- Occlusion axis: hot reload, pane init, timers (stint 0759) -----------

/// Write a minimal manifest-backed CPython-in-WASM plugin to `dir`. `title`
/// becomes the guest's `set_title` on `init`, observable host-side with no
/// paint. Shared fixture for the stint 0759 hidden-window regression guards
/// below.
fn write_hidden_axis_probe(dir: &std::path::Path, title: &str) {
    std::fs::write(
        dir.join("manifest.toml"),
        "schema_version = 2\n\n[plugin]\nid = \"hidden-axis-probe\"\nname = \"Hidden Axis Probe\"\nversion = \"0.1.0\"\ndescription = \"stint 0759 HostHarness fixture\"\n\n[plugin.capabilities]\ncapabilities = [\"timer\"]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"hidden-axis-probe.main\"\ndefault = true\n",
    )
    .expect("write manifest.toml");
    std::fs::write(
        dir.join("main.py"),
        format!(
            "from plexi_sdk.effects import SetTimer, SetTitle\n\
             from plexi_sdk.events import TimerFired\n\
             from plexi_sdk.ui import Column\n\n\
             TIMER_ID = 1\n\n\
             def init(size, args):\n\
             \x20   return [SetTitle({title:?}), SetTimer(TIMER_ID, 30, repeat=False)]\n\n\
             def update(event):\n\
             \x20   if isinstance(event, TimerFired) and event.id == TIMER_ID:\n\
             \x20       return [SetTitle(\"fired\")]\n\
             \x20   return []\n\n\
             def view():\n\
             \x20   return Column([])\n"
        ),
    )
    .expect("write main.py");
}

fn python_pane_has_rendered_tree(h: &HostHarness, pane_id: PaneId) -> bool {
    h.app.windows[h.app.active_window]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .is_some_and(
            |pane| matches!(&pane.runtime, ViewRuntime::Python(p) if p.has_rendered_tree()),
        )
}

/// Stint 0759: `drain_hot_reload_requests` lived in `App::ui` — a watcher
/// save under a fully occluded host sat unserviced until the window was next
/// uncovered (`ui_mailbox: source=hot_reload has N unserviced message(s)`, the
/// stint 0602 live-drive evidence). It now runs from `App::logic`; this
/// rewrites the watched plugin's `main.py` and requires the debounced reload to
/// land through `hidden_frame` passes alone.
#[test]
fn hot_reload_serviced_while_window_hidden() {
    let tmp = tempfile::tempdir().expect("plugin dir");
    write_hidden_axis_probe(tmp.path(), "v1");
    let mut h = HostHarness::new();
    h.app
        .trust_plugin_path_for_test(&tmp.path().to_string_lossy());
    h.app
        .launch_view_by_path_with_layout(&tmp.path().to_string_lossy(), None, None, &[])
        .expect("launch hidden-axis-probe");
    let pane_id = *h.state().open_panes.last().expect("pane appears");

    let start = std::time::Instant::now();
    while python_pane_title(&h, pane_id).as_deref() != Some("v1") {
        h.run_frames(1);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "baseline title must land before the reload is triggered (last title: {:?})",
            python_pane_title(&h, pane_id)
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    // Debounced watcher save: rewrite main.py with a new title. Any file
    // change under the watched plugin dir (main.py included) triggers a reload
    // — every CPython-in-WASM pane is watched unconditionally
    // (`open_python_wasm_view_pane`), independent of the manifest's `watch`
    // flag, which only affects raw process plugins.
    write_hidden_axis_probe(tmp.path(), "v2");
    std::thread::sleep(std::time::Duration::from_millis(
        crate::host::hot_reload::DEBOUNCE_MS + 150,
    ));

    let start = std::time::Instant::now();
    loop {
        h.run_hidden_frames(1);
        if python_pane_title(&h, pane_id).as_deref() == Some("v2") {
            break;
        }
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "hot reload must be serviced on hidden (logic-only) passes alone (last title: {:?})",
            python_pane_title(&h, pane_id)
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    // Stint 1398: the folder was trusted once; an edit reloads with no new ask.
    assert!(
        crate::broker::gate::PermissionMonitor::for_profile(h.profile_dir())
            .unwrap()
            .host_records()
            .pending()
            .is_empty(),
        "an edit in a trusted folder asks nothing"
    );

    // Reload is a launch: once the folder's trust is revoked, the next reload
    // is refused and asks again, and the edited code never runs.
    let monitor = crate::broker::gate::PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let trust = monitor
        .host_records()
        .entries()
        .into_iter()
        .find(|entry| {
            entry.tool == crate::host::plugin_admission::TRUST_FOLDER_TOOL && entry.kind == "allow"
        })
        .expect("the folder trust row");
    assert!(monitor.revoke_grant_id(&trust.id).unwrap(), "trust revoked");
    write_hidden_axis_probe(tmp.path(), "v3");
    assert!(
        !h.app.reload_view_pane(pane_id, "test edit after revoke"),
        "a reload from an untrusted folder is refused"
    );
    h.run_hidden_frames(3);
    assert_ne!(python_pane_title(&h, pane_id).as_deref(), Some("v3"));
    assert!(
        monitor
            .host_records()
            .pending()
            .iter()
            .any(|pending| pending.tool == crate::host::plugin_admission::TRUST_FOLDER_TOOL),
        "the refused reload asks for the folder again"
    );
}

#[test]
fn reload_view_pane_relaunches_python_guest_in_background_window() {
    let plugin = tempfile::tempdir().expect("plugin dir");
    write_hidden_axis_probe(plugin.path(), "v1");
    let mut h = HostHarness::new();
    let path = plugin.path().to_string_lossy();
    h.app.trust_plugin_path_for_test(&path);
    let pane_id = h
        .app
        .launch_view_by_path_with_layout(&path, None, None, &[])
        .expect("launch the Python plugin")
        .expect("Python pane id");
    run_until(&mut h, "the original Python guest to start", &|h| {
        python_runtime_mut(h, pane_id).display_name() == "v1"
    });

    let (plugin_window, _) = h.app.find_pane_in_any_window(pane_id).expect("plugin pane");
    let context_id = h.app.windows[plugin_window].context_id;
    let foreground = push_test_page(&mut h, context_id, 1);
    h.app.active_window = foreground;
    write_hidden_axis_probe(plugin.path(), "v2");
    assert!(
        h.app
            .reload_view_pane(pane_id, "test edit in background window"),
        "reload_view_pane must relaunch the Python pane in the background window"
    );
    run_until(&mut h, "the edited Python guest to start", &|h| {
        python_runtime_mut(h, pane_id).display_name() == "v2"
    });
    assert_eq!(h.app.active_window, foreground);
}

/// Stint 0759: a WASM Python pane's first frame commit depends on
/// `frame_scheduler.poll_render` admission, which used to run only inside
/// `LivePythonPane::ui`. A pane opened under a hidden window never got a
/// `ui()` pass at all, so it never left `lifecycle=starting`. This launches a
/// pane and runs *only* `hidden_frame` passes from the moment it opens —
/// `App::ui` never runs for it — and requires it to reach a committed tree.
#[test]
fn new_wasm_view_pane_reaches_running_while_window_hidden() {
    let tmp = tempfile::tempdir().expect("plugin dir");
    write_hidden_axis_probe(tmp.path(), "v1");
    let mut h = HostHarness::new();
    h.app
        .trust_plugin_path_for_test(&tmp.path().to_string_lossy());
    h.app
        .launch_view_by_path_with_layout(&tmp.path().to_string_lossy(), None, None, &[])
        .expect("launch hidden-axis-probe");
    let pane_id = *h.state().open_panes.last().expect("pane appears");
    assert!(
        !python_pane_has_rendered_tree(&h, pane_id),
        "the pane must not already have a committed tree before any pass runs"
    );

    let start = std::time::Instant::now();
    loop {
        h.run_hidden_frames(1);
        if python_pane_has_rendered_tree(&h, pane_id) {
            break;
        }
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "a newly opened pane must reach lifecycle=running on hidden (logic-only) \
             passes alone — App::ui never ran for it"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Stint 0759: `LivePythonPane::background_tick` deliberately never called
/// `fire_due_timers` — timers were flushed solely by the render request in
/// `ui`, so a `SetTimer` registered by a pane that never gets a `ui()` pass
/// (the active context under a hidden window, exactly like this test) froze
/// forever. This launches a pane whose `init` sets a one-shot 30ms timer and
/// runs only hidden passes; the timer's `update()` handler flips the title to
/// "fired", which must land with `App::ui` never running.
#[test]
fn set_timer_fires_while_window_hidden() {
    let tmp = tempfile::tempdir().expect("plugin dir");
    write_hidden_axis_probe(tmp.path(), "v1");
    let mut h = HostHarness::new();
    h.app
        .trust_plugin_path_for_test(&tmp.path().to_string_lossy());
    h.app
        .launch_view_by_path_with_layout(&tmp.path().to_string_lossy(), None, None, &[])
        .expect("launch hidden-axis-probe");
    let pane_id = *h.state().open_panes.last().expect("pane appears");

    let start = std::time::Instant::now();
    loop {
        h.run_hidden_frames(1);
        if python_pane_title(&h, pane_id).as_deref() == Some("fired") {
            break;
        }
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "a due SetTimer must fire on hidden (logic-only) passes alone (last title: {:?}, error: {:?})",
            python_pane_title(&h, pane_id),
            python_pane_error(&h, pane_id)
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[test]
fn future_timer_keeps_a_hidden_pane_wake_scheduled() {
    let tmp = tempfile::tempdir().expect("plugin dir");
    write_hidden_axis_probe(tmp.path(), "waiting");
    let entry = tmp.path().join("main.py");
    let source = std::fs::read_to_string(&entry).expect("read probe");
    std::fs::write(
        &entry,
        source.replace("30, repeat=False", "60000, repeat=False"),
    )
    .expect("give the timer a future deadline");
    let mut h = HostHarness::new();
    h.app
        .trust_plugin_path_for_test(&tmp.path().to_string_lossy());
    let pane_id = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &tmp.path().to_string_lossy(),
            None,
            None,
            &[],
        )
        .expect("launch timer probe")
        .expect("pane id");
    h.wait_for_first_render(pane_id);
    h.run_hidden_frames(3);
    assert_eq!(python_pane_title(&h, pane_id).as_deref(), Some("waiting"));
    assert!(
        h.app.background_processes_need_wake(true),
        "a registered future timer must keep a hidden host wake scheduled before it becomes due"
    );
}

/// Stint 0751: `mcp.client` is beta-gated (`ReleaseFeature::McpClient`) so a
/// stable-tier host never runs `McpConnection::spawn` on a user's behalf. The
/// server script touches a marker file the instant it starts, so "the gate
/// blocked the connect" and "no child process ever ran" are the same
/// assertion — no OS process inspection needed.
#[cfg(unix)]
#[test]
fn experiment_off_blocks_mcp_client_and_spawns_no_server_process() {
    let _channel = crate::config::set_test_channel("main");
    let profile_dir = tempfile::tempdir().expect("profile dir");
    let _profile = crate::config::set_test_profile_dir(profile_dir.path().to_path_buf());
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();

    let marker = tmp.path().join("spawned");
    let server = tmp.path().join("probe-server.sh");
    std::fs::write(
        &server,
        format!("#!/bin/sh\ntouch {}\nexec sleep 300\n", marker.display()),
    )
    .expect("write probe server");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755))
            .expect("chmod probe server");
    }
    let config_dir = crate::config::config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("mcp_servers.toml"),
        format!("[servers.probe]\ncommand = \"{}\"\n", server.display()),
    )
    .expect("write mcp_servers.toml");

    let pane_id = h.launch_dev_view_without_render("mcp-hidden-probe");
    python_runtime_mut(&mut h, pane_id).remember_declared_for_test();
    let python_title = |h: &HostHarness| -> Option<String> {
        h.app.windows[h.app.active_window]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .and_then(|pane| match &pane.runtime {
                ViewRuntime::Python(p) => Some(p.display_name()),
                _ => None,
            })
    };

    let start = std::time::Instant::now();
    loop {
        h.run_frames(1);
        let title = python_title(&h);
        assert!(
            !matches!(title.as_deref(), Some(t) if t.starts_with("mcp-probe:sent")),
            "a stable-tier host must never spawn the MCP server: {title:?}"
        );
        if title
            .as_deref()
            .is_some_and(|t| t.starts_with("mcp-probe:error"))
        {
            let title = title.expect("checked above");
            assert!(
                title.contains("mcp_client is an experiment"),
                "the gate error must name the required tier and reach the guest: {title}"
            );
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "the release gate error never reached the guest (last title: {title:?})"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    assert!(
        !marker.exists(),
        "stable tier must never spawn the MCP server process"
    );
}

/// Beta-tier sibling of `experiment_off_blocks_mcp_client_and_spawns_no_server_process`:
/// the same manifest and server, on a channel where `ReleaseFeature::McpClient`
/// is enabled, must still reach a real spawn.
#[cfg(unix)]
#[test]
fn experiment_on_allows_mcp_client_and_spawns_the_server_process() {
    let _channel = crate::config::set_test_channel("beta");
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::McpClient]);
    let profile_dir = tempfile::tempdir().expect("profile dir");
    let _profile = crate::config::set_test_profile_dir(profile_dir.path().to_path_buf());
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();

    let marker = tmp.path().join("spawned");
    let server = tmp.path().join("probe-server.sh");
    std::fs::write(
        &server,
        format!("#!/bin/sh\ntouch {}\nexec sleep 300\n", marker.display()),
    )
    .expect("write probe server");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755))
            .expect("chmod probe server");
    }
    let config_dir = crate::config::config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("mcp_servers.toml"),
        format!("[servers.probe]\ncommand = \"{}\"\n", server.display()),
    )
    .expect("write mcp_servers.toml");

    let pane_id = h.launch_dev_view_without_render("mcp-hidden-probe");
    python_runtime_mut(&mut h, pane_id).remember_declared_for_test();
    let python_title = |h: &HostHarness| -> Option<String> {
        h.app.windows[h.app.active_window]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .and_then(|pane| match &pane.runtime {
                ViewRuntime::Python(p) => Some(p.display_name()),
                _ => None,
            })
    };

    let start = std::time::Instant::now();
    loop {
        h.run_frames(1);
        let title = python_title(&h);
        assert!(
            !matches!(title.as_deref(), Some(t) if t.starts_with("mcp-probe:error")),
            "the beta gate must stay open for the existing spawn path: {title:?}"
        );
        if title.as_deref() == Some("mcp-probe:sent") {
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "probe did not reach the sent phase in time (last title: {title:?})"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    // `spawn()` returning success only means the child forked; its own first
    // `touch` is a separate, asynchronous scheduling event, so poll instead
    // of asserting on the first check.
    let marker_start = std::time::Instant::now();
    while !marker.exists() {
        assert!(
            marker_start.elapsed() < std::time::Duration::from_secs(5),
            "beta tier must still spawn the MCP server process"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

// -- Screenshot reply invariant (stints 0495, 0504) -----------------------

/// `plexi host screenshot` must ask the viewport for a capture even while the
/// window is hidden. The request was issued from `App::ui`, which eframe skips
/// entirely on an occluded or minimized host, so no capture was ever requested:
/// the PNG landed only once something un-occluded the window (after the CLI had
/// already timed out — stint 0495), or never at all (stint 0504).
#[test]
fn screenshot_capture_requested_on_hidden_passes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.run_frames(1);

    let response_file = crate::testing::reply::expect("hidden-screenshot");
    h.inject_ipc(HostRequest::Screenshot {
        pane_id: None,
        output_path: tmp.path().join("hidden.png").to_string_lossy().into_owned(),
        response_file,
    });
    h.run_hidden_frames(1);

    let pending = h
        .app
        .pending_screenshots
        .first()
        .expect("request must stay queued until the viewport delivers a capture");
    assert!(
        pending.capture_requested_at.is_some(),
        "a hidden (logic-only) pass must still issue the viewport capture request"
    );
}

/// Every screenshot request gets a typed reply — including when the compositor
/// never produces a frame at all. Before the bounded deadline the request sat
/// queued forever: no PNG, no response file, and nothing in the host log, so
/// the CLI reported its own generic timeout and the failure was
/// indistinguishable from a hung host.
#[test]
fn screenshot_without_viewport_delivery_replies_with_typed_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.run_frames(1);

    let response_file = crate::testing::reply::expect("stalled-screenshot");
    let output_path = tmp
        .path()
        .join("stalled.png")
        .to_string_lossy()
        .into_owned();
    h.inject_ipc(HostRequest::Screenshot {
        pane_id: None,
        output_path: output_path.clone(),
        response_file: response_file.clone(),
    });
    h.run_hidden_frames(1);

    // No capture is ever delivered. Nothing may be written before the deadline.
    h.run_hidden_frames(3);
    assert!(
        !crate::testing::reply::answered(&response_file),
        "a request inside its deadline must not be answered early"
    );

    // Age the request past its deadline rather than sleeping for it.
    h.app
        .pending_screenshots
        .iter_mut()
        .for_each(|request| request.expires_at = std::time::Instant::now());
    h.run_hidden_frames(1);

    let response = crate::testing::reply::json(&response_file);
    let error = response["error"]
        .as_str()
        .expect("undelivered screenshot must reply with a typed error");
    assert!(
        error.contains("screenshot readback did not complete"),
        "error must name the failure verbatim for the CLI to surface: {error}"
    );
    assert!(
        h.app.pending_screenshots.is_empty(),
        "an expired request must be dropped, not answered twice"
    );
    assert!(
        !std::path::Path::new(&output_path).exists(),
        "a failed capture must not leave a partial PNG behind"
    );
}

/// The deadline is a backstop, not a replacement: a delivered capture still
/// fulfills normally and writes the PNG plus a success response.
#[test]
fn screenshot_delivered_capture_still_fulfills() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.run_frames(1);

    let response_file = crate::testing::reply::expect("delivered-screenshot");
    let output_path = tmp
        .path()
        .join("delivered.png")
        .to_string_lossy()
        .into_owned();
    h.inject_ipc(HostRequest::Screenshot {
        pane_id: None,
        output_path: output_path.clone(),
        response_file: response_file.clone(),
    });
    h.run_frames(1);

    // Stand in for wgpu's asynchronous readback, which no headless pass can
    // produce: hand the plugin the capture event eframe would have injected.
    let image = std::sync::Arc::new(egui::ColorImage::filled(
        [64, 48],
        egui::Color32::from_rgb(10, 20, 30),
    ));
    let raw_input = egui::RawInput {
        events: vec![egui::Event::Screenshot {
            viewport_id: egui::ViewportId::ROOT,
            user_data: egui::UserData::new(
                h.app.pending_screenshots[0].capture_requested_at.unwrap(),
            ),
            image,
        }],
        ..Default::default()
    };
    let ctx = h.ctx.clone();
    h.app.fulfill_screenshot_events(&ctx, &raw_input);

    let response = crate::testing::reply::json(&response_file);
    assert_eq!(
        response["ok"].as_bool(),
        Some(true),
        "a delivered capture must reply with success: {response}"
    );
    assert!(
        std::path::Path::new(&output_path).exists(),
        "a delivered capture must write the PNG"
    );
    assert!(
        h.app.pending_screenshots.is_empty(),
        "a fulfilled request must be dequeued"
    );
}

/// A late capture from a timed-out request must never be reported as a fresh
/// result for the next CLI caller. Nor may another viewport satisfy the root.
#[test]
fn screenshot_rejects_unmatched_and_wrong_viewport_events() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let response_file = crate::testing::reply::expect("fresh-screenshot");
    h.inject_ipc(HostRequest::Screenshot {
        pane_id: None,
        output_path: tmp.path().join("fresh.png").to_string_lossy().into_owned(),
        response_file: response_file.clone(),
    });
    h.run_hidden_frames(1);
    let issued = h.app.pending_screenshots[0].capture_requested_at.unwrap();
    for (viewport_id, user_data) in [
        (egui::ViewportId::ROOT, egui::UserData::default()),
        (
            egui::ViewportId::ROOT,
            egui::UserData::new(issued - std::time::Duration::from_secs(1)),
        ),
        (
            egui::ViewportId::from_hash_of("other"),
            egui::UserData::new(issued),
        ),
    ] {
        let input = egui::RawInput {
            events: vec![egui::Event::Screenshot {
                viewport_id,
                user_data,
                image: std::sync::Arc::new(egui::ColorImage::filled([8, 8], egui::Color32::RED)),
            }],
            ..Default::default()
        };
        h.app.fulfill_screenshot_events(&h.ctx.clone(), &input);
        assert!(
            !crate::testing::reply::answered(&response_file),
            "unmatched capture was accepted"
        );
        assert_eq!(h.app.pending_screenshots.len(), 1);
    }
}
