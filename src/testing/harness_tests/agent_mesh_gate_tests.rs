use super::*;

// Host admission must apply before resolution, focus, history reads or spawning.
fn assert_agent_mesh_ipc_gate(route: &str) {
    for enabled in [false, true] {
        assert_agent_mesh_ipc_gate_enabled(route, enabled);
    }
}

fn assert_agent_mesh_ipc_gate_enabled(route: &str, enabled: bool) {
    let mut h = HostHarness::new();
    let fx = AgentFocusFixture::new();
    let _experiments = crate::release::set_test_experiments(if enabled {
        &[crate::release::ReleaseFeature::AgentMesh]
    } else {
        &[]
    });
    let caller = h.add_focused_terminal();
    let response = crate::testing::reply::expect(route);
    let request = match route {
        "AgentOpen" => HostRequest::AgentOpen {
            name: "researcher".into(),
            cwd: fx.proj_dir.to_string_lossy().into_owned(),
            response_file: response.clone(),
        },
        "AgentSpawn" => {
            let mut request = fx.spawn();
            if let HostRequest::AgentSpawn { response_file, .. } = &mut request {
                *response_file = response.clone();
            }
            request
        }
        "AgentReopen" => {
            let record = researcher_history_record(&fx.proj_dir, "gate-session", "pi");
            crate::workspace::append_agent_history(&record).unwrap();
            HostRequest::AgentReopen {
                query: record.run_id,
                subcontext: None,
                response_file: response.clone(),
            }
        }
        _ => panic!("unknown route"),
    };
    let before = pane_total(&h);
    let logs = crate::testing::test_log::capture();
    h.inject_from_pane(caller, request);
    h.run_frames(2);
    let reply = crate::testing::reply::json(&response);
    assert_eq!(reply["ok"], enabled, "{route} enabled={enabled}: {reply}");
    if route == "AgentOpen" {
        let gates: Vec<_> = logs
            .records()
            .into_iter()
            .filter(|(_, line)| {
                line.starts_with("release_gate:") && line.contains("experiment=agent_mesh")
            })
            .collect();
        assert_eq!(gates.len(), 1, "one admission trace per request: {gates:?}");
        assert_eq!(gates[0].0, log::Level::Info);
        assert!(gates[0].1.contains("request=AgentOpen"), "{gates:?}");
        assert!(gates[0]
            .1
            .contains(if enabled { "admitted" } else { "denied" }));
        assert!(
            !logs
                .records()
                .iter()
                .any(|(level, line)| *level == log::Level::Warn && line.contains("agent_mesh")),
            "gate denial must not add a warning: {:?}",
            logs.records()
        );
    }
    if enabled {
        assert!(reply["pane_id"].as_u64().is_some(), "{reply}");
        assert_eq!(pane_total(&h), before + 1, "{route}");
    } else {
        let error = reply["error"].as_str().expect("gate error");
        assert!(error.contains("agent_mesh"), "{error}");
        assert!(error.contains("experiments enable agent_mesh"), "{error}");
        assert_eq!(pane_total(&h), before, "{route} must have no side effects");
        assert_eq!(h.app.active_focused_pane_id(), Some(caller));
    }
}

#[test]
fn agent_mesh_gate_agent_open_success_logs_once() {
    assert_agent_mesh_ipc_gate_enabled("AgentOpen", true);
}

#[test]
fn agent_mesh_gate_agent_open_ipc() {
    assert_agent_mesh_ipc_gate("AgentOpen");
}

#[test]
fn agent_mesh_gate_agent_spawn_ipc() {
    assert_agent_mesh_ipc_gate("AgentSpawn");
}

#[test]
fn agent_mesh_gate_agent_reopen_ipc() {
    assert_agent_mesh_ipc_gate("AgentReopen");
}

#[test]
fn agent_mesh_gate_palette_launch_routes() {
    let mut h = HostHarness::new();
    let fx = AgentFocusFixture::new();
    let _experiments = crate::release::set_test_experiments(&[]);
    h.app.notifications_enabled = true;
    let caller = h.add_focused_terminal();
    let before = pane_total(&h);
    for step in [
        "agent start researcher",
        "agent spawn researcher --task test",
        "agent open researcher",
    ] {
        h.app.pending_notifications.clear();
        h.write_saved_command_fixture(
            "gate-test",
            toml::Table::from_iter([(
                "steps".into(),
                vec![format!("{step} --cwd '{}'", fx.proj_dir.display())].into(),
            )]),
        );
        h.app.queue_user_command("gate-test", None);
        h.hidden_frame();
        assert!(
            h.app
                .pending_notifications
                .iter()
                .any(|n| n.body.contains("experiments enable agent_mesh")),
            "denial must reach the user"
        );
        h.run_frames(2);
        assert!(h.app.pending_user_commands.is_empty());
        assert_eq!(pane_total(&h), before, "{step}");
        assert_eq!(h.app.active_focused_pane_id(), Some(caller));
    }
}

#[test]
fn agent_mesh_gate_sealed_enable_without_restart_starts_agent() {
    let mut h = HostHarness::new();
    let fx = AgentFocusFixture::new();
    drop(crate::release::set_test_experiments(&[]));
    let spawn = |h: &mut HostHarness| {
        let request = fx.spawn();
        let response = agent_spawn_reply(&request);
        h.app
            .handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostSystem, request);
        crate::testing::reply::json(&response)["ok"].clone()
    };
    assert_eq!(spawn(&mut h), false);
    crate::broker::host_policy::enable_for_test(
        &fx.profile_dir,
        &[crate::release::ReleaseFeature::AgentMesh],
    );
    assert_eq!(spawn(&mut h), true);
    crate::broker::host_policy::disable_for_test(&fx.profile_dir);
    assert_eq!(spawn(&mut h), false);
}

#[test]
fn agent_mesh_gate_agent_call_ipc() {
    for enabled in [false, true] {
        let mut h = HostHarness::new();
        let fx = AgentFocusFixture::new();
        let _experiments = crate::release::set_test_experiments(if enabled {
            &[crate::release::ReleaseFeature::AgentMesh]
        } else {
            &[]
        });
        let response = crate::testing::reply::expect("call-gate");
        h.inject_ipc(HostRequest::AgentCall {
            role: "researcher".into(),
            task: "Research".into(),
            call_credential: None,
            cwd: Some(fx.proj_dir.to_string_lossy().into_owned()),
            worktree: None,
            asynchronous: true,
            handoff: false,
            response_file: response.clone(),
        });
        h.hidden_frame();
        let reply = crate::testing::reply::json(&response);
        assert_eq!(reply["ok"], enabled, "{reply}");
        if !enabled {
            assert!(
                reply["error"]
                    .as_str()
                    .unwrap()
                    .contains("experiments enable agent_mesh"),
                "{reply}"
            );
            assert!(h.app.agent_tool_children.is_empty());
        }
    }
}

#[test]
fn agent_mesh_gate_team_run_ipc() {
    for enabled in [false, true] {
        let mut h = HostHarness::new();
        let shell = h.add_focused_terminal();
        let _experiments = crate::release::set_test_experiments(if enabled {
            &[crate::release::ReleaseFeature::AgentMesh]
        } else {
            &[]
        });
        let root = h.workspace_root();
        let dir = root
            .join(crate::config::workspace_channel_dir())
            .join("teams");
        std::fs::create_dir_all(&dir).unwrap();
        let mut team = crate::agent::team::builtin();
        for member in &mut team.members {
            member.harness = "script".into();
            member.command = Some("sleep 30".into());
        }
        std::fs::write(dir.join("gate-team.toml"), toml::to_string(&team).unwrap()).unwrap();
        let response = crate::testing::reply::expect("team-gate");
        h.inject_from_pane(shell, HostRequest::AgentsApi {
            op: "team_run".into(),
            payload: serde_json::json!({"workspace":root,"name":"gate-team","question":"Choose","out":root.join("out")}),
            response_file: response.clone(),
        });
        h.hidden_frame();
        assert_eq!(!h.app.team_runs.is_empty(), enabled);
        if !enabled {
            let reply = crate::testing::reply::json(&response);
            assert_eq!(reply["ok"], false);
            assert!(
                reply["error"]
                    .as_str()
                    .unwrap()
                    .contains("experiments enable agent_mesh"),
                "{reply}"
            );
            assert!(!root.join("out").exists());
        }
    }
}

#[test]
fn agent_mesh_gate_queued_palette_open_shows_denial() {
    let mut h = HostHarness::new();
    let _experiments = crate::release::set_test_experiments(&[]);
    h.app.notifications_enabled = true;
    h.write_saved_command_fixture(
        "open-researcher",
        toml::Table::from_iter([("steps".into(), vec!["agent open researcher"].into())]),
    );
    h.app.queue_user_command(
        "open-researcher",
        Some(crate::cli::UserCommandScope::Workspace),
    );
    h.hidden_frame();
    assert!(h
        .app
        .pending_notifications
        .iter()
        .any(|n| n.body.contains("experiments enable agent_mesh")));
    assert!(h.app.pending_user_commands.is_empty());
}
