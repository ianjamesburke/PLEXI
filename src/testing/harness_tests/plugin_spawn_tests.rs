use super::*;

/// An app's terminal `SpawnPane` is answered with the pane that was actually
/// installed, and a construction failure is answered with `PaneSpawnError`,
/// never a `PaneSpawned` for an id nothing occupies (stint 1632, round 3 R1).
#[test]
fn launch_plan_plugin_spawn_pane_reports_the_installed_terminal_or_its_failure() {
    use plexi_protocol::PlexiEvent;
    let mut h = HostHarness::new();
    let (requester, received) = add_pipe_test_pane(&mut h, 0);
    h.focus_pane(requester);
    let spawn = |request_id: &str| crate::app::view_trait::ViewCommand::SpawnPane {
        type_id: "terminal".to_string(),
        layout: "split_h".to_string(),
        args: Vec::new(),
        from_pane_id: None,
        request_id: Some(request_id.to_string()),
        target_context: None,
        emitter: None,
    };
    let panes_before = h.app.windows[0].panes.len();
    {
        let _entry = crate::pane_ops::construct::probes::on_backend_entry(|_| {
            Err("injected backend failure".into())
        });
        queue_pipe_command(&mut h, requester, spawn("fails"));
        h.run_hidden_frames(1);
    }
    let events = received.lock().expect("event log").clone();
    assert!(
        events.iter().any(|event| matches!(event,
            PlexiEvent::PaneSpawnError { reason, request_id: Some(id) }
                if id == "fails" && reason.contains("injected backend failure"))),
        "a failed construction is reported: {events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(event,
            PlexiEvent::PaneSpawned { request_id: Some(id), .. } if id == "fails")),
        "no PaneSpawned for a pane that was never installed: {events:?}"
    );
    assert_eq!(h.app.windows[0].panes.len(), panes_before);

    queue_pipe_command(&mut h, requester, spawn("starts"));
    h.run_hidden_frames(1);
    let events = received.lock().expect("event log").clone();
    let spawned = events
        .iter()
        .find_map(|event| match event {
            PlexiEvent::PaneSpawned {
                pane_id,
                request_id: Some(id),
            } if id == "starts" => Some(*pane_id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a started terminal is reported: {events:?}"));
    assert!(
        h.app.windows[0]
            .panes
            .get(&spawned)
            .and_then(crate::host::pane::Pane::as_terminal)
            .is_some(),
        "PaneSpawned names the installed terminal {spawned}"
    );
}

/// Wrap a fresh pipe pane in window 0 into a subcontext through the real
/// production wrap path, returning `(parent_context, child_context,
/// child_window)`. Only the router learns the child's parent, as in the
/// installed host.
fn wrap_pipe_pane_into_subcontext(h: &mut HostHarness) -> (u64, u64, usize) {
    let parent = h.app.windows[0].context_id;
    let (wrapped, _) = add_pipe_test_pane(h, 0);
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[wrapped], wrapped, Some("child".into())));
    let child = h
        .app
        .router
        .iter()
        .find(|c| c.parent_id == Some(parent))
        .map(|c| c.context_id)
        .expect("the wrap created a child context");
    let child_win = h
        .app
        .windows
        .iter()
        .position(|w| w.context_id == child)
        .expect("the child context has a window");
    (parent, child, child_win)
}

/// Stint 1341: a view in a parent context spawns a pane into a subcontext the
/// host created, and the pane lands in the child's window.
#[test]
fn sdk_spawn_pane_into_a_real_subcontext_lands_in_the_child() {
    use plexi_protocol::PlexiEvent;
    let mut h = HostHarness::new();
    let (requester, received) = add_pipe_test_pane(&mut h, 0);
    let (_, child, child_win) = wrap_pipe_pane_into_subcontext(&mut h);
    queue_pipe_command(
        &mut h,
        requester,
        crate::app::view_trait::ViewCommand::SpawnPane {
            type_id: "terminal".to_string(),
            layout: "split_h".to_string(),
            args: Vec::new(),
            from_pane_id: None,
            request_id: Some("into-child".to_string()),
            target_context: Some(child),
            emitter: None,
        },
    );
    h.run_hidden_frames(1);
    let replies = received.lock().unwrap().clone();
    let spawned = replies
        .iter()
        .find_map(|event| match event {
            PlexiEvent::PaneSpawned {
                pane_id,
                request_id: Some(r),
            } if r == "into-child" => Some(*pane_id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the spawn into the child succeeds: {replies:?}"));
    assert!(
        h.app.windows[child_win]
            .panes
            .get(&spawned)
            .is_some_and(|p| p.as_terminal().is_some()),
        "the terminal is installed in the child context's window"
    );
}

/// Stint 1341: a view in a parent context may query the rolled-up state of a
/// subcontext the host created.
#[test]
fn query_context_state_from_parent_answers_for_a_real_subcontext() {
    use plexi_protocol::PlexiEvent;
    let mut h = HostHarness::new();
    let (requester, received) = add_pipe_test_pane(&mut h, 0);
    let (_, child, _) = wrap_pipe_pane_into_subcontext(&mut h);
    queue_pipe_command(
        &mut h,
        requester,
        crate::app::view_trait::ViewCommand::QueryContextState {
            sender_pane_id: requester,
            context_id: child,
        },
    );
    h.run_hidden_frames(1);
    let replies = received.lock().unwrap().clone();
    assert!(
        replies.iter().any(|event| matches!(event,
            PlexiEvent::ContextStateResponse { state } if state.context_id == child)),
        "the parent pane receives the child's state: {replies:?}"
    );
}

/// Round 3/4 R1: an SDK `spawn_pane` is answered exactly once, with its
/// request id, to the view that emitted it, whatever window or view has focus
/// and wherever the pane lands. A background view in context A asks for a
/// terminal in A's child context B while B's window focuses another view:
/// success, a construction failure, an invalid target, an empty target
/// window, and a request held behind an overlay each reach the requester and
/// no other view.
#[test]
fn sdk_spawn_pane_reply_reaches_only_its_emitter() {
    use plexi_protocol::PlexiEvent;
    let mut h = HostHarness::new();
    let context_a = h.app.windows[0].context_id;
    let (requester, received) = add_pipe_test_pane(&mut h, 0);
    let (_, _) = add_pipe_test_pane(&mut h, 0);
    let context_b = crate::testing::reserve_test_context_id();
    let root_b = tempfile::tempdir().expect("root b");
    let win_b = push_secondary_context(&mut h, context_b, root_b.path());
    if let Some(index) = h.app.router.position(|c| c.context_id == context_b) {
        h.app.router.get_mut(index).parent_id = Some(context_a);
    }
    let (bystander, overheard) = add_pipe_test_pane(&mut h, win_b);
    // B's window focuses the bystander, and B is the active window.
    let focus_bystander = |h: &mut HostHarness| {
        h.app.active_window = win_b;
        let tile = h.app.windows[win_b]
            .tree
            .tiles
            .find_pane(&bystander)
            .unwrap();
        h.app.set_window_focused_pane(win_b, tile);
    };
    focus_bystander(&mut h);
    assert_eq!(h.app.windows[h.app.active_window].context_id, context_b);
    let spawn =
        |request_id: &str, target: Option<u64>| crate::app::view_trait::ViewCommand::SpawnPane {
            type_id: "terminal".to_string(),
            layout: "split_h".to_string(),
            args: Vec::new(),
            from_pane_id: None,
            request_id: Some(request_id.to_string()),
            target_context: target,
            emitter: None,
        };
    let replies_to = |log: &std::sync::Arc<std::sync::Mutex<Vec<PlexiEvent>>>, id: &str| {
        log.lock()
            .unwrap()
            .iter()
            .filter(|event| {
                matches!(event,
                    PlexiEvent::PaneSpawned { request_id: Some(r), .. }
                    | PlexiEvent::PaneSpawnError { request_id: Some(r), .. } if r == id)
            })
            .cloned()
            .collect::<Vec<_>>()
    };

    queue_pipe_command(&mut h, requester, spawn("ok", Some(context_b)));
    h.run_hidden_frames(1);
    let ok = replies_to(&received, "ok");
    assert!(
        matches!(ok.as_slice(), [PlexiEvent::PaneSpawned { pane_id, .. }]
            if h.app.windows[win_b].panes.get(pane_id).is_some_and(|p| p.as_terminal().is_some())),
        "one PaneSpawned naming the installed terminal: {ok:?}"
    );

    {
        let _entry = crate::pane_ops::construct::probes::on_backend_entry(|_| {
            Err("injected backend failure".into())
        });
        queue_pipe_command(&mut h, requester, spawn("fails", Some(context_b)));
        h.run_hidden_frames(1);
    }
    assert!(matches!(
        replies_to(&received, "fails").as_slice(),
        [PlexiEvent::PaneSpawnError { .. }]
    ));

    queue_pipe_command(&mut h, requester, spawn("invalid", Some(u64::MAX)));
    h.run_hidden_frames(1);
    assert!(matches!(
        replies_to(&received, "invalid").as_slice(),
        [PlexiEvent::PaneSpawnError { .. }]
    ));

    let context_c = crate::testing::reserve_test_context_id();
    let root_c = tempfile::tempdir().expect("root c");
    push_secondary_context(&mut h, context_c, root_c.path());
    if let Some(index) = h.app.router.position(|c| c.context_id == context_c) {
        h.app.router.get_mut(index).parent_id = Some(context_a);
    }
    queue_pipe_command(&mut h, requester, spawn("empty", Some(context_c)));
    h.run_hidden_frames(1);
    assert!(matches!(
        replies_to(&received, "empty").as_slice(),
        [PlexiEvent::PaneSpawnError { .. }]
    ));

    // Held behind an overlay, then released.
    h.app.attention_queue.open = true;
    h.app.sync_attention_queue_layer();
    queue_pipe_command(&mut h, requester, spawn("held", Some(context_b)));
    h.run_hidden_frames(1);
    assert!(
        replies_to(&received, "held").is_empty(),
        "held while the overlay owns input"
    );
    focus_bystander(&mut h);
    h.app.attention_queue.open = false;
    h.app.sync_attention_queue_layer();
    h.run_hidden_frames(1);
    assert!(matches!(
        replies_to(&received, "held").as_slice(),
        [PlexiEvent::PaneSpawned { .. }]
    ));

    for id in ["ok", "fails", "invalid", "empty", "held"] {
        assert!(
            replies_to(&overheard, id).is_empty(),
            "the focused bystander heard {id}"
        );
    }

    // Round 5 P2-2: the emitter's slot is taken by a different view while
    // its request is held. The reply belongs to the emitting instance, which
    // is gone, so the replacement in the same slot hears nothing.
    h.app.attention_queue.open = true;
    h.app.sync_attention_queue_layer();
    queue_pipe_command(&mut h, requester, spawn("replaced", Some(context_b)));
    h.run_hidden_frames(1);
    let (replacement, replacement_heard) = pipe_test_view(requester);
    h.app.windows[0]
        .take_pane(requester)
        .expect("the emitter's slot");
    h.app.windows[0]
        .panes
        .insert(requester, replacement)
        .unwrap();
    h.app.attention_queue.open = false;
    h.app.sync_attention_queue_layer();
    h.run_hidden_frames(1);
    assert!(
        replies_to(&replacement_heard, "replaced").is_empty(),
        "a view that later occupies the slot hears nothing"
    );
    assert!(replies_to(&received, "replaced").is_empty());
}

/// Stint 1666: only input the host owns resolves secrets. A linked terminal
/// a view asks for and a scheduled routine start in a workspace with an
/// injected secret. A desktop terminal in
/// the same directory is the control. Each admission traces its provenance
/// and secret policy.
#[test]
fn spawn_secrets_linked_terminal_and_routine_resolve_no_secret() {
    use crate::broker::pane_authority::{Provenance, SecretEligibility};
    use plexi_protocol::PlexiEvent;
    use std::collections::HashMap;
    let logs = crate::testing::test_log::capture();
    let mut h = HostHarness::new();
    let tmp = tempfile::tempdir().expect("secret dir");
    let dir = crate::platform::path::canonical_or_self(tmp.path());
    let injected = "API_KEY_1666_FRESH";
    let workspace_dir = dir.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&workspace_dir).expect("workspace dir");
    std::fs::write(
        workspace_dir.join("workspace.toml"),
        "id = \"ws-1666-fresh\"\n",
    )
    .expect("workspace.toml");
    std::fs::write(
        workspace_dir.join("secrets.toml"),
        format!("fallback = true\n\n[terminal.env]\ninject = [\"{injected}\"]\n"),
    )
    .expect("secrets.toml");
    crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
        .set(&format!("plexi:ws-1666-fresh:{injected}"), "workspace-1666")
        .expect("in-memory system store");
    crate::workspace::secrets::approve_workspace_for_test(&dir);
    let (view, received) = add_pipe_test_pane(&mut h, 0);
    h.focus_pane(view);
    h.app.set_context_root(dir.clone(), None);

    // Control: a desktop terminal in the directory resolves the workspace secret.
    crate::host::shell::secret_reads::take();
    let context = h.app.pane_context_env_for_window(0);
    let launch = h
        .app
        .desktop_terminal_launch(context, Some(dir.clone()), None);
    let env = crate::pane_ops::construct::probes::env_at_backend_entry(launch);
    assert_eq!(
        env.get(injected).map(String::as_str),
        Some("workspace-1666")
    );
    let reads = crate::host::shell::secret_reads::take();
    assert!(
        reads.iter().any(|(class, _)| *class == "terminal"),
        "{reads:?}"
    );

    let envs = std::rc::Rc::new(std::cell::RefCell::new(
        Vec::<HashMap<String, String>>::new(),
    ));
    let record = envs.clone();
    let _entry = crate::pane_ops::construct::probes::on_backend_entry(move |settings| {
        record.borrow_mut().push(settings.env.clone());
        Ok(())
    });
    let no_secret = |h: &HostHarness, label: &str, pane: u64, provenance: Provenance| {
        let reads = crate::host::shell::secret_reads::take();
        assert_eq!(reads, Vec::new(), "{label}: no secret resolver read");
        let env = envs.borrow_mut().pop().expect("backend entered");
        assert!(
            !env.contains_key(injected),
            "{label}: workspace-injected secret arrived"
        );
        let grant = h.app.pane_authority(pane).expect("grant").grant().clone();
        assert_eq!(grant.provenance, provenance, "{label}");
        assert_eq!(grant.secrets, SecretEligibility::none(), "{label}");
        let trace = format!("pane_authority: admitted pane={pane} provenance={provenance:?}");
        assert!(
            logs.lines().iter().any(|line| line.contains(&trace)
                && line.contains("secrets=SecretEligibility { workspace_terminal_env: false, workspace_root: None }")),
            "{label}: admission traces provenance and secret policy"
        );
    };

    let routine = h
        .app
        .fire_routine("secret-probe-1666", "true", "", false, &dir)
        .expect("routine pane");
    no_secret(&h, "routine", routine, Provenance::HostSystem);

    queue_pipe_command(
        &mut h,
        view,
        crate::app::view_trait::ViewCommand::RequestLinkedTerminal {
            sender_pane_id: view,
            request_id: "linked-1666".to_string(),
            cwd: Some(dir.to_string_lossy().into_owned()),
            label: None,
            place_below: true,
        },
    );
    h.run_hidden_frames(1);
    let linked = received
        .lock()
        .expect("event log")
        .iter()
        .find_map(|event| match event {
            PlexiEvent::LinkedTerminalReady {
                request_id,
                terminal_pane_id,
            } if request_id == "linked-1666" => Some(*terminal_pane_id),
            _ => None,
        })
        .expect("linked terminal ready");
    assert_ne!(linked, 0, "the linked terminal was installed");
    no_secret(
        &h,
        "linked terminal",
        linked,
        Provenance::PluginInstance { pane_id: view },
    );
}

/// Stint 1666: an SDK terminal lands only in its validated destination, the
/// requester's own context or a descendant it names, and takes its
/// credential scope from there. An anchor outside that destination is
/// refused, with or without a target context, and an unnamed destination is
/// the requester's context, never whichever window is active. The legacy
/// `SpawnView("terminal")` route is admitted the same way. Both issued
/// credentials authenticate to the destination's scope.
#[test]
fn sdk_terminal_spawn_takes_credentials_only_from_its_validated_destination() {
    use plexi_protocol::PlexiEvent;
    crate::app::host_mcp::ensure_test_discovery();
    let mut h = HostHarness::new();
    let monitor = crate::broker::gate::PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let issued = std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashMap::<
        u64,
        (String, String),
    >::new()));
    let record = issued.clone();
    let _publish = crate::pane_ops::construct::probes::on_publish(move |pane_id, env| {
        record.borrow_mut().insert(
            pane_id,
            (
                env["PLEXI_CALL_CREDENTIAL"].clone(),
                env["PLEXI_HOST_MCP_TOKEN"].clone(),
            ),
        );
    });
    let context_a = h.app.windows[0].context_id;
    let root_a = tempfile::tempdir().expect("root a");
    h.app
        .set_context_root(root_a.path().to_path_buf(), Some(context_a));
    let (requester, received) = add_pipe_test_pane(&mut h, 0);
    let context_b = crate::testing::reserve_test_context_id();
    let root_b = tempfile::tempdir().expect("root b");
    let win_b = push_secondary_context(&mut h, context_b, root_b.path());
    if let Some(index) = h.app.router.position(|c| c.context_id == context_b) {
        h.app.router.get_mut(index).parent_id = Some(context_a);
    }
    let (inside_b, _) = add_pipe_test_pane(&mut h, win_b);
    // C is no descendant of A.
    let context_c = crate::testing::reserve_test_context_id();
    let root_c = tempfile::tempdir().expect("root c");
    let win_c = push_secondary_context(&mut h, context_c, root_c.path());
    let (outside, _) = add_pipe_test_pane(&mut h, win_c);
    let spawn = |id: &str, from: Option<u64>, target: Option<u64>| {
        crate::app::view_trait::ViewCommand::SpawnPane {
            type_id: "terminal".to_string(),
            layout: "split_h".to_string(),
            args: Vec::new(),
            from_pane_id: from,
            request_id: Some(id.to_string()),
            target_context: target,
            emitter: None,
        }
    };
    let outcome = |h: &mut HostHarness, id: &str, from: Option<u64>, target: Option<u64>| {
        queue_pipe_command(h, requester, spawn(id, from, target));
        h.run_hidden_frames(1);
        received
            .lock()
            .expect("event log")
            .iter()
            .find_map(|event| match event {
                PlexiEvent::PaneSpawned {
                    pane_id,
                    request_id: Some(r),
                } if r == id => Some(Ok(*pane_id)),
                PlexiEvent::PaneSpawnError {
                    reason,
                    request_id: Some(r),
                } if r == id => Some(Err(reason.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{id}: one reply"))
    };
    // The recorded grant and both issued credentials agree on one scope.
    let scope_of = |h: &HostHarness, pane: u64| {
        let scope = h
            .app
            .pane_authority(pane)
            .expect("grant")
            .grant()
            .scope
            .clone();
        let (call, mcp) = issued.borrow()[&pane].clone();
        let bound = monitor
            .credential_authority(&call)
            .expect("the call credential authenticates");
        assert_eq!(bound.pane_id(), pane);
        let live = bound.scope();
        assert_eq!(
            (live.context_id, live.workspace_root),
            (scope.context_id, scope.workspace_root.clone()),
            "call credential scope"
        );
        assert_eq!(
            crate::app::host_mcp::authenticated_context_for_test(&mcp),
            Some(scope.context_id),
            "host MCP bearer context"
        );
        assert_eq!(
            crate::app::host_mcp::authenticated_workspace_for_test(&mcp),
            Some(scope.workspace_root.clone()),
            "host MCP bearer root"
        );
        (scope.context_id, scope.workspace_root)
    };
    let canonical = |p: &std::path::Path| crate::platform::path::canonical_or_self(p);
    let c_panes = h.app.windows[win_c].panes.len();

    let error = outcome(&mut h, "outside-target", Some(outside), Some(context_b))
        .expect_err("an anchor outside the target context is refused");
    assert!(error.contains(&format!("origin pane {outside}")), "{error}");
    let error = outcome(&mut h, "outside-untargeted", Some(outside), None)
        .expect_err("an anchor outside the requester's reach is refused");
    assert!(error.contains(&format!("origin pane {outside}")), "{error}");
    assert_eq!(
        h.app.windows[win_c].panes.len(),
        c_panes,
        "nothing landed in C"
    );

    let pane = outcome(&mut h, "inside-target", Some(inside_b), Some(context_b))
        .expect("an anchor inside the target context starts");
    assert!(h.app.windows[win_b].panes.get(&pane).is_some());
    assert_eq!(scope_of(&h, pane), (context_b, canonical(root_b.path())));

    // C's window is active; the requester names no destination.
    h.app.active_window = win_c;
    let pane = outcome(&mut h, "unnamed", None, None).expect("lands in the requester's context");
    assert!(h.app.windows[0].panes.get(&pane).is_some());
    assert_eq!(scope_of(&h, pane), (context_a, canonical(root_a.path())));
    assert_eq!(
        h.app.windows[win_c].panes.len(),
        c_panes,
        "nothing landed in C"
    );

    // The legacy `SpawnView` route, with C still active.
    h.app.active_window = win_c;
    queue_pipe_command(
        &mut h,
        requester,
        crate::app::view_trait::ViewCommand::SpawnView {
            type_id: "terminal".to_string(),
            layout: None,
            args: Vec::new(),
            emitter: None,
        },
    );
    h.run_hidden_frames(1);
    let opened = received
        .lock()
        .expect("event log")
        .iter()
        .find_map(|event| match event {
            PlexiEvent::ViewOpened { pane_id, type_id } if type_id == "terminal" => Some(*pane_id),
            _ => None,
        })
        .expect("ViewOpened for the terminal");
    assert!(h.app.windows[0].panes.get(&opened).is_some());
    let grant = h.app.pane_authority(opened).expect("grant").grant().clone();
    assert_eq!(
        grant.provenance,
        crate::broker::pane_authority::Provenance::PluginInstance { pane_id: requester }
    );
    assert_eq!(
        grant.secrets,
        crate::broker::pane_authority::SecretEligibility::none()
    );
    assert_eq!(scope_of(&h, opened), (context_a, canonical(root_a.path())));
    assert_eq!(
        h.app.windows[win_c].panes.len(),
        c_panes,
        "nothing landed in C"
    );
}

/// Stint 1666: every route a view can ask for a terminal by (`SpawnPane`,
/// `SpawnView`, a component's `Spawn` effect, `RequestLinkedTerminal`) admits
/// it as that view's: plugin-instance provenance, and no secret read or
/// received in a directory holding one. View launch refuses "terminal".
#[test]
fn plugin_terminal_routes_all_admit_the_requesting_view() {
    use crate::app::view_trait::ViewCommand;
    use crate::broker::pane_authority::{Provenance, SecretEligibility};
    let mut h = HostHarness::new();
    let tmp = tempfile::tempdir().expect("secret dir");
    let dir = crate::platform::path::canonical_or_self(tmp.path());
    let sentinel = "PLEXI_WORKSPACE_SENTINEL_1666_ROUTES";
    let cfg =
        crate::workspace::secrets::init_workspace(&dir, &crate::config::workspace_channel_dir())
            .unwrap();
    let store = crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST);
    let account = crate::workspace::secrets::workspace_account_for_test(&cfg.id, sentinel);
    store.set(&account, "routes-1666").unwrap();
    crate::workspace::secrets::write_terminal_env_inject(&dir, sentinel, true).unwrap();
    crate::workspace::secrets::approve_workspace_for_test(&dir);
    let (view, _received) = add_pipe_test_pane(&mut h, 0);
    h.focus_pane(view);
    h.app.set_context_root(dir.clone(), None);
    let envs = std::rc::Rc::new(std::cell::RefCell::new(Vec::<
        std::collections::HashMap<String, String>,
    >::new()));
    let record = envs.clone();
    let _entry = crate::pane_ops::construct::probes::on_backend_entry(move |settings| {
        record.borrow_mut().push(settings.env.clone());
        Ok(())
    });
    let terminals = |h: &HostHarness| -> std::collections::HashSet<u64> {
        h.app
            .windows
            .iter()
            .flat_map(|w| w.panes.iter())
            .filter(|(_, pane)| pane.as_terminal().is_some())
            .map(|(id, _)| *id)
            .collect()
    };
    let routes = vec![
        (
            "SpawnPane",
            ViewCommand::SpawnPane {
                type_id: "terminal".to_string(),
                layout: "split_h".to_string(),
                args: Vec::new(),
                from_pane_id: None,
                request_id: Some("route".to_string()),
                target_context: None,
                emitter: None,
            },
        ),
        (
            "SpawnView",
            ViewCommand::SpawnView {
                type_id: "terminal".to_string(),
                layout: None,
                args: Vec::new(),
                emitter: None,
            },
        ),
        (
            "component Spawn effect",
            ViewCommand::WasmHostEffect {
                pane_id: 0,
                effect: crate::host::wasm_pane::WasmHostEffect::Spawn {
                    plugin_id: "terminal".to_string(),
                    layout: None,
                    args: Vec::new(),
                },
                emitter: None,
            },
        ),
        (
            "linked terminal",
            ViewCommand::RequestLinkedTerminal {
                sender_pane_id: view,
                request_id: "route".to_string(),
                cwd: Some(dir.to_string_lossy().into_owned()),
                label: None,
                place_below: true,
            },
        ),
    ];
    for (label, command) in routes {
        let before = terminals(&h);
        crate::host::shell::secret_reads::take();
        queue_pipe_command(&mut h, view, command);
        h.run_hidden_frames(1);
        let opened: Vec<u64> = terminals(&h).difference(&before).copied().collect();
        let [terminal] = opened[..] else {
            panic!("{label}: one terminal opened, got {opened:?}");
        };
        let grant = h
            .app
            .pane_authority(terminal)
            .expect("grant")
            .grant()
            .clone();
        assert_eq!(
            grant.provenance,
            Provenance::PluginInstance { pane_id: view },
            "{label}"
        );
        assert_eq!(grant.secrets, SecretEligibility::none(), "{label}");
        assert_eq!(
            crate::host::shell::secret_reads::take(),
            Vec::new(),
            "{label}: no secret resolver read"
        );
        let env = envs.borrow_mut().pop().expect("backend entered");
        assert!(
            !env.contains_key(sentinel),
            "{label}: workspace secret arrived"
        );
    }
    assert_eq!(
        h.app
            .launch_view_by_id_with_layout("terminal", None, &[], None),
        Err("'terminal' is not a view".to_string())
    );
}

/// Stint 1666 review round 2: the legacy view terminal routes keep alpha's
/// launch while taking the view's admission. One argument naming an
/// executable whose path holds a space and a shell metacharacter runs as
/// exactly that argv word, and the terminal stays open and focused after the
/// command returns.
#[test]
#[ignore = "requires-pty"]
fn legacy_view_terminal_routes_run_argv_and_stay_open() {
    use crate::app::view_trait::ViewCommand;
    use std::os::unix::fs::PermissionsExt;
    let _shell = crate::host::shell::set_test_shell_override("/bin/sh");
    let mut h = HostHarness::new();
    let (view, _received) = add_pipe_test_pane(&mut h, 0);
    let tmp = tempfile::tempdir().expect("script dir");
    let dir = tmp.path().join("dir with space;semi");
    std::fs::create_dir_all(&dir).expect("script dir");
    let terminals = |h: &HostHarness| -> std::collections::HashSet<u64> {
        h.app.windows[0]
            .panes
            .iter()
            .filter(|(_, pane)| pane.as_terminal().is_some())
            .map(|(id, _)| *id)
            .collect()
    };
    let routes: [(&str, fn(Vec<String>) -> ViewCommand); 2] = [
        ("spawn-view", |args| ViewCommand::SpawnView {
            type_id: "terminal".to_string(),
            layout: None,
            args,
            emitter: None,
        }),
        ("component-spawn", |args| ViewCommand::WasmHostEffect {
            pane_id: 0,
            effect: crate::host::wasm_pane::WasmHostEffect::Spawn {
                plugin_id: "terminal".to_string(),
                layout: None,
                args,
            },
            emitter: None,
        }),
    ];
    for (label, command) in routes {
        let marker = tmp.path().join(format!("{label}.out"));
        let script = dir.join(format!("run {label};$x.sh"));
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s|%s' \"$#\" \"$0\" > '{}'\n",
                marker.display()
            ),
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        h.focus_pane(view);
        let before = terminals(&h);
        queue_pipe_command(
            &mut h,
            view,
            command(vec![script.to_string_lossy().into_owned()]),
        );
        h.run_hidden_frames(1);
        let opened: Vec<u64> = terminals(&h).difference(&before).copied().collect();
        let [terminal] = opened[..] else {
            panic!("{label}: one terminal opened, got {opened:?}");
        };
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
        while std::fs::read_to_string(&marker).map_or(true, |out| out.is_empty()) {
            assert!(
                std::time::Instant::now() < deadline,
                "{label}: the script did not run as one argv word"
            );
            h.run_frames(1);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&marker).expect("marker"),
            format!("0|{}", script.display()),
            "{label}: exact argv"
        );
        // The command has returned; the terminal outlives it.
        for _ in 0..30 {
            h.run_frames(1);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            terminals(&h).contains(&terminal),
            "{label}: the terminal stays open after its command"
        );
        let focused = h.app.windows[0].focused_pane.expect("focus");
        assert_eq!(
            h.app.windows[0].tree.tiles.get(focused),
            Some(&egui_tiles::Tile::Pane(terminal)),
            "{label}: the new terminal takes focus"
        );
    }
}

/// Round 6 P2-2: a request held behind an overlay belongs to the guest that
/// made it. A hot reload ends that guest: its held requests are retired and
/// none is carried out or answered for the relaunched guest.
#[test]
fn sdk_held_request_is_retired_by_a_guest_reload() {
    let mut h = HostHarness::new();
    let pane_id = h.launch_dev_view("node-click-probe");
    let incarnation = h
        .app
        .windows
        .iter()
        .find_map(|w| w.panes.get(&pane_id))
        .and_then(crate::host::pane::Pane::as_view)
        .unwrap()
        .incarnation;
    h.app.attention_queue.open = true;
    h.app.sync_attention_queue_layer();
    h.app
        .overlay_held_cmds
        .push(crate::app::view_trait::ViewCommand::SpawnPane {
            type_id: "terminal".to_string(),
            layout: "split_h".to_string(),
            args: Vec::new(),
            from_pane_id: None,
            request_id: Some("held".to_string()),
            target_context: None,
            emitter: Some(crate::app::view_trait::ViewEmitter {
                pane_id,
                incarnation,
            }),
        });
    assert!(h
        .app
        .reload_view_pane(pane_id, "test: reload during a held request"));
    assert!(
        h.app.overlay_held_cmds.is_empty(),
        "the old guest's request is retired"
    );
    let renewed = h
        .app
        .windows
        .iter()
        .find_map(|w| w.panes.get(&pane_id))
        .and_then(crate::host::pane::Pane::as_view)
        .unwrap()
        .incarnation;
    assert_ne!(
        renewed, incarnation,
        "the relaunched guest is a new emitter"
    );
    let panes = h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>();
    h.app.attention_queue.open = false;
    h.app.sync_attention_queue_layer();
    h.run_hidden_frames(2);
    assert_eq!(
        h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>(),
        panes,
        "nothing launched for the ended guest"
    );
}

/// Stint 1671: a request the old guest queued in the runtime but the host has
/// not drained yet belongs to that guest. A hot reload drops it, so it never
/// runs stamped as the new guest; a request the new guest makes still runs.
#[test]
fn python_reload_drops_requests_the_old_guest_left_queued() {
    use crate::app::view_trait::ViewCommand;
    let mut h = HostHarness::new();
    let logs = crate::testing::test_log::capture();
    let pane_id = h.launch_dev_view("node-click-probe");
    let spawn_pane = || ViewCommand::SpawnPane {
        type_id: "terminal".to_string(),
        layout: "split_h".to_string(),
        args: Vec::new(),
        from_pane_id: None,
        request_id: None,
        target_context: None,
        emitter: None,
    };
    let queue = |h: &mut HostHarness, command: ViewCommand| {
        let view = h
            .app
            .windows
            .iter_mut()
            .find_map(|w| w.panes.get_mut(&pane_id))
            .and_then(crate::host::pane::Pane::as_view_mut)
            .expect("the Python pane");
        let crate::host::pane::ViewRuntime::Python(runtime) = &mut view.runtime else {
            panic!("node-click-probe runs on the Python runtime");
        };
        runtime.queue_guest_command_for_test(command);
    };
    let count = |h: &HostHarness| h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>();
    let panes = count(&h);

    queue(&mut h, spawn_pane());
    queue(
        &mut h,
        ViewCommand::SpawnView {
            type_id: "file_browser".to_string(),
            layout: Some("split_h".to_string()),
            args: Vec::new(),
            emitter: None,
        },
    );
    assert!(h
        .app
        .reload_view_pane(pane_id, "test: reload with queued requests"));
    h.run_hidden_frames(2);
    assert_eq!(count(&h), panes, "nothing starts for the ended guest");
    assert!(
        logs.lines().iter().any(|line| line.contains(
            "relaunch dropped 2 command(s) the old guest queued: [\"SpawnPane\", \"SpawnView\"]"
        )),
        "the drop is traced with its count and verbs"
    );

    queue(&mut h, spawn_pane());
    h.run_hidden_frames(2);
    assert_eq!(count(&h), panes + 1, "the new guest's request runs");
}
