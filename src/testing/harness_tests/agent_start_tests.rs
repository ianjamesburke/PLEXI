use super::*;

/// A nudge must consume a queued request even when idle polling just ran.
#[test]
fn queued_spawn_wake_bypasses_idle_throttle_while_hidden() {
    let mut h = HostHarness::new();
    let queue = crate::config::config_dir().join("spawn-queue");
    std::fs::create_dir_all(&queue).unwrap();
    let response = crate::testing::reply::expect("wake-spawn");
    let request = queue.join("wake.json");
    std::fs::write(
        &request,
        serde_json::json!({
            "type_id": "text-editor", "name": "wake-regression",
            "response_file": response,
        })
        .to_string(),
    )
    .unwrap();
    h.app.last_notify_poll = std::time::Instant::now();
    h.hidden_frame();
    assert!(request.exists(), "idle polling remains throttled");
    h.app.last_notify_poll = std::time::Instant::now();
    h.inject_ipc(HostRequest::Wake);
    h.hidden_frame();
    assert!(
        !request.exists(),
        "wake must consume the queue in this logic pass"
    );
    assert!(crate::testing::reply::json(&response)["pane_id"]
        .as_u64()
        .is_some());
}

#[test]
fn agent_start_spawns_interactive_pane_in_project_dir_with_agent_metadata_env_and_posture() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let fake_home = tempfile::tempdir().expect("fake home");
    let profile_dir = fake_home.path().join(".plexi-alpha");
    std::fs::create_dir_all(&profile_dir).unwrap();
    let _profile_guard = crate::config::set_test_profile_dir(profile_dir.clone());

    // Seed global `researcher` agent with [harness] and [permissions] posture.
    let agent_dir = profile_dir.join("agents").join("researcher");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("AGENT.md"),
        "You are an interactive researcher.\n",
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.toml"),
        "[agent]\nid = \"researcher\"\ndisplay_name = \"Researcher\"\n\n[harness]\ncli = \"pi\"\nmodel = \"openrouter/~z-ai/glm-flash-latest\"\n\n[permissions]\ndefault_posture = \"deny\"\nallow = [\"pane.send\"]\n",
    )
    .unwrap();

    let proj_dir = fake_home.path().join("temp").join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let stops = vec![fake_home.path().to_path_buf()];

    let start_payload = crate::cli::agent::agent_start_payload(
        "researcher",
        &proj_dir,
        Some("Investigate module"),
        &stops,
    )
    .expect("resolve agent start payload");

    let mut h = HostHarness::new();
    let _profile_guard = crate::config::set_test_profile_dir(profile_dir.clone());
    let spawn_reply = crate::testing::reply::expect("agent-start-spawn");
    let mut req_json = start_payload.clone();
    #[cfg(unix)]
    let _shell = use_inert_agent_shell(fake_home.path());
    assert!(start_payload.get("command").is_none());
    req_json["response_file"] = serde_json::Value::String(spawn_reply.clone());

    let plugin_req: HostRequest =
        serde_json::from_value(req_json).expect("valid AgentSpawn request");
    h.inject_in_process(plugin_req);
    h.hidden_frame();

    let spawned = crate::testing::reply::json(&spawn_reply);
    assert_eq!(
        spawned["ok"], true,
        "agent start spawn must succeed: {spawned}"
    );
    let pane_id = spawned["pane_id"].as_u64().expect("pane_id");

    // Verify PLEXI_* env and permission posture on the spawned pane.
    let term = h.app.windows[0].panes[&pane_id]
        .as_terminal()
        .expect("terminal pane");
    assert_eq!(term.agent_role.as_deref(), Some("researcher"));
    assert_eq!(term.agent_harness.as_deref(), Some("pi"));
    assert!(!term.ephemeral);
    assert_eq!(
        term.spawn_env.get("PLEXI_AGENT_ROLE").map(String::as_str),
        Some("researcher")
    );
    assert_eq!(
        term.spawn_env
            .get("PLEXI_AGENT_HARNESS")
            .map(String::as_str),
        Some("pi")
    );
    assert_eq!(
        term.spawn_env.get("PLEXI_PANE_ID").map(String::as_str),
        Some(pane_id.to_string().as_str())
    );
    let posture = term
        .permission_ceiling()
        .ok()
        .flatten()
        .expect("permission posture snapshotted from settings.toml");
    assert!(
        posture.allow.iter().any(|s| s == "pane.send"),
        "expected pane.send in allow list: {posture:?}"
    );
    assert_eq!(
        posture.default_posture,
        crate::broker::Decision::Deny,
        "expected default_posture = Deny: {posture:?}"
    );

    // Verify `pane list --json` shows `agent=researcher` and `cwd` set to `~/temp/proj`.
    let list_reply = crate::testing::reply::expect("agent-start-pane-list");
    h.inject_ipc(HostRequest::ListPanes {
        response_file: list_reply.clone(),
        context_id: None,
    });
    h.hidden_frame();

    let list_json = crate::testing::reply::json(&list_reply);
    let entry = list_json
        .as_array()
        .expect("pane list array")
        .iter()
        .find(|e| e["id"].as_u64() == Some(pane_id))
        .expect("started agent pane in pane list");
    assert_eq!(entry["title"], "researcher");
    assert_eq!(entry["agent_role"], "researcher");
    assert_eq!(entry["agent_harness"], "pi");
    assert_eq!(entry["agent"]["agent"], "researcher");
    assert_eq!(entry["agent"]["state"], "working");
    assert_eq!(entry["spawned_by"], "human");
    let expected_cwd = proj_dir.canonicalize().unwrap_or_else(|_| proj_dir.clone());
    let actual_cwd = std::path::PathBuf::from(entry["cwd"].as_str().expect("pane cwd"))
        .canonicalize()
        .unwrap_or_else(|_| std::path::PathBuf::from(entry["cwd"].as_str().unwrap()));
    assert_eq!(actual_cwd, expected_cwd);
}

/// Stint 1117 baseline-red: an interactive `agent start` from a focused
/// terminal must hand focus (and ordinary unaddressed typed input) to the new
/// conversation. Reverting the production fix leaves focus on the caller.
#[test]
fn agent_start_from_focused_terminal_focuses_new_pane_and_routes_typed_input() {
    let fx = AgentFocusFixture::new();
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    assert_eq!(
        h.app.host_input_owner(),
        crate::app::input_owner::InputOwner::Pane(caller)
    );

    let req = fx.start();
    let reply = agent_spawn_reply(&req);
    h.inject_from_pane(caller, req);
    h.hidden_frame();
    let spawned = crate::testing::reply::json(&reply);
    assert_eq!(spawned["ok"], true, "agent start must succeed: {spawned}");
    let new_pane = spawned["pane_id"].as_u64().expect("new pane id");
    assert_ne!(new_pane, caller);

    h.run_frames(3);
    assert_eq!(
        h.app.active_focused_pane_id(),
        Some(new_pane),
        "authoritative focus must move to the new conversation"
    );
    assert_eq!(
        h.app.host_input_owner(),
        crate::app::input_owner::InputOwner::Pane(new_pane),
        "input ownership must agree with the focus ring"
    );
    let ctx_id = h.app.router.active().context_id;
    assert_eq!(
        h.app.ensure_authoritative_strip(ctx_id).focused_pane,
        Some(new_pane),
        "strip focus must follow"
    );

    h.terminal_backend(caller).enable_input_tap();
    h.terminal_backend(new_pane).enable_input_tap();
    h.frame(egui::RawInput {
        events: vec![egui::Event::Text("hello".into())],
        ..Default::default()
    });
    assert_eq!(
        h.terminal_backend(new_pane).take_input_tap(),
        b"hello",
        "unaddressed typed input must reach the new conversation"
    );
    assert!(
        h.terminal_backend(caller).take_input_tap().is_empty(),
        "the invoking pane must not receive the typed input"
    );
}

/// Stint 1117: background `agent spawn` (worker/call/team path) never steals
/// the caller's focus.
#[test]
fn agent_spawn_background_worker_preserves_caller_focus() {
    let fx = AgentFocusFixture::new();
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let req = fx.spawn();
    let reply = agent_spawn_reply(&req);
    h.inject_from_pane(caller, req);
    h.run_frames(3);
    assert_eq!(crate::testing::reply::json(&reply)["ok"], true);
    assert_eq!(h.app.active_focused_pane_id(), Some(caller));
    assert_eq!(
        h.app.host_input_owner(),
        crate::app::input_owner::InputOwner::Pane(caller)
    );
}

/// Stint 1117: a caller the host cannot identify must not manufacture a
/// focus handoff (stint 1285: there is no claimed caller id to go stale).
#[test]
fn agent_start_with_stale_caller_preserves_focus() {
    let fx = AgentFocusFixture::new();
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    h.inject_socket(fx.start(), None);
    h.run_frames(3);
    assert_eq!(h.app.active_focused_pane_id(), Some(caller));
    assert_eq!(
        h.app.host_input_owner(),
        crate::app::input_owner::InputOwner::Pane(caller)
    );
}

/// Stint 1117: a caller living in a background context must not pull the
/// user's active context onto the new conversation.
#[test]
fn agent_start_from_background_context_caller_preserves_active_focus() {
    let fx = AgentFocusFixture::new();
    let mut h = HostHarness::new();
    let background_caller = h.add_focused_terminal();
    let active_ctx = h.app.create_context_without_pty("front", None);
    let front_idx = h.app.windows.len() - 1;
    let (tile, front_pane) = h.app.add_view_pane_in_window(front_idx, "front");
    h.app.windows[front_idx].navigate_to(tile);
    h.run_frames(2);
    assert_eq!(h.app.router.active().context_id, active_ctx);
    assert_eq!(h.app.active_focused_pane_id(), Some(front_pane));

    h.inject_from_pane(background_caller, fx.start());
    h.run_frames(3);
    assert_eq!(h.app.router.active().context_id, active_ctx);
    assert_eq!(h.app.active_focused_pane_id(), Some(front_pane));
}

/// An unknown agent is refused before launch and focus stays with the caller.
#[test]
fn agent_start_unknown_agent_fails_before_launch_and_preserves_focus() {
    let fx = AgentFocusFixture::new();
    let mut h = HostHarness::new();
    let caller = h.add_focused_terminal();
    let before = h.app.windows[0].panes.len();
    let mut request =
        crate::cli::agent::agent_start_payload("no-such-agent", &fx.proj_dir, None, &fx.stops())
            .unwrap();
    let response = crate::testing::reply::expect("unknown-role");
    request["response_file"] = serde_json::json!(response);
    let _profile = crate::config::set_test_profile_dir(fx.profile_dir.clone());
    h.inject_from_pane(caller, serde_json::from_value(request).unwrap());
    h.run_frames(2);
    let reply = crate::testing::reply::json(&response);
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply["error"].as_str().unwrap().contains("no-such-agent"),
        "{reply}"
    );
    assert_eq!(h.app.windows[0].panes.len(), before);
    assert_eq!(h.app.active_focused_pane_id(), Some(caller));
}

#[test]
fn unified_provenance_tracks_human_agent_team_and_system_origins_and_renders_pane_tree() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let mut h = HostHarness::new();
    let human_shell = h.add_focused_terminal();
    let workspace = h.workspace_root();
    let profile = h.profile_dir().to_path_buf();

    // 1. Human-spawned lead agent (`researcher`).
    let spawn_lead_reply = crate::testing::reply::expect("spawn-lead");
    h.inject_from_pane(
        human_shell,
        HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "researcher".into(),
            harness: "pi".into(),
            command: "sleep 30".into(),
            task: Some("Investigate auth flow".into()),
            subcontext: None,
            ephemeral: Some(false),
            name: None,
            cwd: Some(workspace.to_string_lossy().into_owned()),
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: spawn_lead_reply.clone(),
        },
    );
    h.hidden_frame();
    let lead_resp = crate::testing::reply::json(&spawn_lead_reply);
    assert_eq!(lead_resp["ok"], true);
    let lead_pane = lead_resp["pane_id"].as_u64().unwrap();
    // A socket request is the pane that sent it, never the person (stint 1285).
    assert_eq!(lead_resp["spawned_by"], format!("pane:{human_shell}"));

    // 2. Agent-spawned child (`auditor`) from `lead_pane` (`researcher`).
    let spawn_child_reply = crate::testing::reply::expect("spawn-child");
    h.inject_from_pane(
        lead_pane,
        HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "auditor".into(),
            harness: "claude".into(),
            command: "sleep 30".into(),
            task: Some("Audit token lifetimes".into()),
            subcontext: None,
            ephemeral: Some(false),
            name: None,
            cwd: Some(workspace.to_string_lossy().into_owned()),
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: spawn_child_reply.clone(),
        },
    );
    h.hidden_frame();
    let child_resp = crate::testing::reply::json(&spawn_child_reply);
    assert_eq!(child_resp["ok"], true);
    let child_pane = child_resp["pane_id"].as_u64().unwrap();
    assert_eq!(child_resp["spawned_by"], "agent:researcher");
    assert_eq!(child_resp["parent_pane_id"], lead_pane);

    // 3. Team-spawned members (`team:consult-experts/<run_id>`).
    let team_reply = crate::testing::reply::expect("team-provenance-reply");
    h.app
        .start_team(
            &serde_json::json!({
                "workspace": workspace,
                "state_dir": profile,
                "name": "consult-experts",
                "question": "Choose caching layer",
                "out": workspace.join("team-out"),
            }),
            // A host-started team bounded by the members' tools.
            &crate::agent::runs::AgentsCaller::Host {
                ceiling: ["agents.review", "agents.ping", "agents.admin"]
                    .iter()
                    .map(|tool| crate::agent::runs::CeilingRow {
                        tool: tool.to_string(),
                        decision: crate::broker::Decision::Allow,
                        duration: crate::broker::GrantDuration::Always,
                        expires_at: None,
                        bound_run: None,
                    })
                    .collect(),
            },
            team_reply.as_str(),
        )
        .unwrap();
    let team_run_id = h.app.team_runs[0].run_ids[0].clone();
    let team_member_pane = h.app.team_runs[0].members[0].0;
    let expected_team_spawner = format!("team:consult-experts/{team_run_id}");

    // 4. System-spawned routine pane (`system`).
    let routine_pane = h
        .app
        .fire_routine("nightly-lint", "sleep 30", "", false, &workspace)
        .expect("routine pane");

    // Verify `pane list --json` and `format_pane_tree` across all 4 origins.
    let list_reply = crate::testing::reply::expect("provenance-pane-list");
    h.inject_ipc(HostRequest::ListPanes {
        response_file: list_reply.clone(),
        context_id: None,
    });
    h.hidden_frame();
    let panes = crate::testing::reply::json(&list_reply);
    let arr = panes.as_array().expect("panes array");

    let find_pane = |id: u64| -> &serde_json::Value {
        arr.iter()
            .find(|p| p["id"].as_u64() == Some(id))
            .unwrap_or_else(|| panic!("missing pane {id} in {arr:?}"))
    };
    assert_eq!(
        find_pane(lead_pane)["spawned_by"],
        format!("pane:{human_shell}")
    );
    assert_eq!(find_pane(child_pane)["spawned_by"], "agent:researcher");
    assert_eq!(find_pane(child_pane)["parent_pane_id"], lead_pane);
    assert_eq!(
        find_pane(team_member_pane)["spawned_by"],
        expected_team_spawner
    );
    assert_eq!(find_pane(routine_pane)["spawned_by"], "system");

    // Verify GUI badges (`format_spawned_by_badge`).
    assert_eq!(
        crate::host::pane::format_spawned_by_badge(Some("human")).as_deref(),
        Some("spawned by you")
    );
    assert_eq!(
        crate::host::pane::format_spawned_by_badge(Some("agent:researcher")).as_deref(),
        Some("spawned by researcher")
    );
    assert_eq!(
        crate::host::pane::format_spawned_by_badge(Some(&expected_team_spawner)).as_deref(),
        Some(format!("spawned by {expected_team_spawner}").as_str())
    );
    assert_eq!(
        crate::host::pane::format_spawned_by_badge(Some("system")).as_deref(),
        Some("spawned by system")
    );

    // Verify `pane tree` text and JSON formatting.
    let tree_text = crate::cli::pane::format_pane_tree(arr, false);
    assert!(
        tree_text.contains(&format!("└── #{lead_pane} agent:researcher"))
            && tree_text.contains("(spawned by human)"),
        "unexpected tree_text:\n{tree_text}"
    );
    assert!(
        tree_text.contains(&format!("    └── #{child_pane} agent:auditor"))
            && tree_text.contains("(spawned by agent:researcher)"),
        "unexpected tree_text:\n{tree_text}"
    );
    assert!(
        tree_text.contains(&format!("(spawned by {expected_team_spawner})")),
        "unexpected tree_text:\n{tree_text}"
    );
    assert!(
        tree_text.contains(&format!("#{routine_pane} "))
            && tree_text.contains("(spawned by system)"),
        "unexpected tree_text:\n{tree_text}"
    );
    let tree_json: serde_json::Value =
        serde_json::from_str(&crate::cli::pane::format_pane_tree(arr, true)).unwrap();
    assert!(
        tree_json.is_array() || tree_json.is_object(),
        "expected JSON from format_pane_tree(arr, true): {tree_json}"
    );
}

#[test]
fn orderly_child_result_batching_on_parent_idle_and_wait_deduplication_and_closed_parent_readability(
) {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    use plexi_protocol::AgentState;
    let mut h = HostHarness::new();
    let human_shell = h.add_focused_terminal();

    // Spawn interactive parent agent (`lead`), initially Working (mid-turn).
    let lead_reply = crate::testing::reply::expect("spawn-lead");
    h.inject_from_pane(
        human_shell,
        HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "lead".into(),
            harness: "pi".into(),
            command: "sleep 30".into(),
            task: Some("Coordinate two workers".into()),
            subcontext: None,
            ephemeral: Some(false),
            name: None,
            cwd: None,
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: lead_reply.clone(),
        },
    );
    h.hidden_frame();
    let lead_id = crate::testing::reply::json(&lead_reply)["pane_id"]
        .as_u64()
        .unwrap();

    // Spawn 3 child workers under `lead_id`.
    let mut child_ids = Vec::new();
    for i in 1..=3 {
        let rep = crate::testing::reply::expect(&format!("spawn-worker-{i}"));
        h.inject_from_pane(
            lead_id,
            HostRequest::AgentSpawn {
                anchor_pane: None,
                role: format!("worker-{i}"),
                harness: "claude".into(),
                command: "sleep 30".into(),
                task: Some(format!("Subtask {i}")),
                subcontext: None,
                ephemeral: Some(false),
                name: None,
                cwd: None,
                worktree: None,
                result_schema: None,
                initial_slots: vec![],
                focus: false,
                response_file: rep.clone(),
            },
        );
        h.hidden_frame();
        child_ids.push(
            crate::testing::reply::json(&rep)["pane_id"]
                .as_u64()
                .unwrap(),
        );
    }
    let (c1, c2, c3) = (child_ids[0], child_ids[1], child_ids[2]);

    // 1. Children 1 and 2 finish via `agent done` while `lead_id` is still Working (mid-turn).
    for (cid, label, ans) in [(c1, "first Done", "alpha"), (c2, "second Done", "beta")] {
        let done_rep = crate::testing::reply::expect(&format!("done-{cid}"));
        h.inject_ipc(HostRequest::AgentDone {
            pane_id: cid,
            result: Some(serde_json::json!({"answer": ans}).to_string()),
            summary: Some(label.to_string()),
            response_file: done_rep.clone(),
        });
        h.hidden_frame();
        assert_eq!(crate::testing::reply::json(&done_rep)["ok"], true);
    }

    // Because `lead_id` is Working, results MUST be queued on `lead_id`, NOT delivered yet.
    {
        let lead_term = h.app.windows[0].panes[&lead_id].as_terminal().unwrap();
        assert_eq!(
            lead_term.pending_child_results.len(),
            2,
            "two children finishing mid-turn must queue on parent pane"
        );
        assert!(
            !h.app.delivered_child_batches.contains_key(&lead_id),
            "must not type results into parent mid-turn"
        );
    }

    // Verify `agents_view` surfaces `pending_child_results_count == 2` for GUI badge ("2 results waiting").
    let fleet = h.app.agents_view(plexi_protocol::FleetFilter::All);
    let lead_row = fleet
        .tasks
        .iter()
        .flat_map(|t| &t.rows)
        .find(|r| r.pane_id == lead_id)
        .expect("lead row in fleet");
    assert_eq!(lead_row.pending_child_results_count, 2);

    // 2. When `lead_id` reports `Idle`, ALL queued results (c1 and c2) are delivered as ONE batched turn!
    h.inject_ipc(HostRequest::SetAgentState {
        pane_id: lead_id,
        state: AgentState::Idle,
        agent: "pi".into(),
        detail: None,
        session_id: Some("lead-sess-1".into()),
        event: Some("Stop".into()),
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();

    {
        let lead_term = h.app.windows[0].panes[&lead_id].as_terminal().unwrap();
        assert!(
            lead_term.pending_child_results.is_empty(),
            "queued child results must be drained when parent reports Idle"
        );
    }
    let batches = h
        .app
        .delivered_child_batches
        .get(&lead_id)
        .expect("delivered batch recorded");
    assert_eq!(
        batches.len(),
        1,
        "two queued results must be delivered as ONE batched turn"
    );
    assert!(batches[0].contains("[Plexi child results (2)]"));
    assert!(batches[0].contains(&format!("worker-1 (#{c1}) [completed]: first Done")));
    assert!(batches[0].contains(&format!("worker-2 (#{c2}) [completed]: second Done")));

    // 3. `wait-then-no-duplicate`: put `lead_id` back in Working state, pull `c3` via `AgentWait`,
    //    finish `c3`, then transition `lead_id` to `Idle` -> `c3` is NOT re-delivered!
    // Clear any in-flight submit from batch 1 first.
    h.app.pending_submits.clear();
    h.inject_ipc(HostRequest::SetAgentState {
        pane_id: lead_id,
        state: AgentState::Working,
        agent: "pi".into(),
        detail: None,
        session_id: Some("lead-sess-1".into()),
        event: Some("UserPromptSubmit".into()),
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();

    let wait_c3_reply = crate::testing::reply::expect("wait-c3");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![c3],
        timeout_secs: 30.0,
        response_file: wait_c3_reply.clone(),
    });
    h.hidden_frame();
    assert!(
        !crate::testing::reply::answered(&wait_c3_reply),
        "AgentWait must block until c3 finishes"
    );

    let done_c3_reply = crate::testing::reply::expect("done-c3");
    h.inject_ipc(HostRequest::AgentDone {
        pane_id: c3,
        result: Some(serde_json::json!({"answer": "gamma"}).to_string()),
        summary: Some("third Done".into()),
        response_file: done_c3_reply.clone(),
    });
    h.hidden_frame();

    let waited_json = crate::testing::reply::json(&wait_c3_reply);
    assert_eq!(waited_json["ok"], true);
    assert_eq!(waited_json["results"][0]["pane_id"], c3);
    assert_eq!(waited_json["results"][0]["result"]["answer"], "gamma");

    // Transition `lead_id` to Idle -> no second batch is delivered because c3 was pulled via AgentWait!
    h.inject_ipc(HostRequest::SetAgentState {
        pane_id: lead_id,
        state: AgentState::Idle,
        agent: "pi".into(),
        detail: None,
        session_id: Some("lead-sess-1".into()),
        event: Some("Stop".into()),
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();
    assert_eq!(
        h.app.delivered_child_batches[&lead_id].len(),
        1,
        "result pulled via AgentWait must not be re-delivered on parent Idle"
    );

    // 4. Close parent pane (`lead_id`) -> child results remain readable via CLI (`AgentWait` and `ResultRead`).
    let close_lead = crate::testing::reply::expect("close-lead");
    h.inject_ipc(HostRequest::ClosePane {
        pane_id: lead_id,
        response_file: Some(close_lead),
    });
    h.hidden_frame();
    assert!(h.app.find_pane_in_any_window(lead_id).is_none());

    let wait_after_close = crate::testing::reply::expect("wait-after-parent-close");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![c1, c2, c3],
        timeout_secs: 5.0,
        response_file: wait_after_close.clone(),
    });
    h.hidden_frame();
    let after_close_json = crate::testing::reply::json(&wait_after_close);
    assert_eq!(after_close_json["ok"], true);
    assert_eq!(after_close_json["results"].as_array().unwrap().len(), 3);
}

#[test]
fn plain_human_shell_spawner_does_not_retain_pending_child_results_badge() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let dir = tempfile::tempdir().expect("tempdir");
    let _profile_guard = crate::config::set_test_profile_dir(dir.path().to_path_buf());
    let mut h = HostHarness::new();
    let human_shell_id = h.add_focused_terminal();

    let spawn_reply = crate::testing::reply::expect("human-spawn-worker");
    h.inject_from_pane(
        human_shell_id,
        HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "helper".into(),
            harness: "script".into(),
            command: "sleep 30".into(),
            task: None,
            subcontext: None,
            ephemeral: Some(false),
            name: None,
            cwd: Some(dir.path().to_string_lossy().into_owned()),
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: spawn_reply.clone(),
        },
    );
    h.hidden_frame();
    let spawn_json = crate::testing::reply::json(&spawn_reply);
    let worker_id = spawn_json["pane_id"].as_u64().expect("worker pane_id");

    let done_reply = crate::testing::reply::expect("worker-done");
    h.inject_ipc(HostRequest::AgentDone {
        pane_id: worker_id,
        result: Some(serde_json::json!({"ok": true}).to_string()),
        summary: Some("helper finished".into()),
        response_file: done_reply.clone(),
    });
    h.hidden_frame();
    let done_json = crate::testing::reply::json(&done_reply);
    assert_eq!(done_json["ok"], true);

    let human_term = h.app.windows[0].panes[&human_shell_id]
        .as_terminal()
        .expect("human shell terminal");
    assert!(
        human_term.pending_child_results.is_empty(),
        "plain human shell must not accumulate pending_child_results that never drain"
    );
    assert!(
        h.app.pulled_child_results.contains(&worker_id),
        "child result from plain-shell spawner must be marked delivered"
    );

    let list_reply = crate::testing::reply::expect("list-panes-after-done");
    h.inject_ipc(HostRequest::ListPanes {
        context_id: None,
        response_file: list_reply.clone(),
    });
    h.hidden_frame();
    let list_json = crate::testing::reply::json(&list_reply);
    let panes = list_json.as_array().expect("panes array");
    let human_entry = panes
        .iter()
        .find(|p| p["id"].as_u64() == Some(human_shell_id))
        .expect("human shell entry in list_panes");
    assert_eq!(human_entry["pending_child_results_count"], 0);

    let tree_text = crate::cli::pane::format_pane_tree(panes, false);
    assert!(
        !tree_text.contains("result waiting") && !tree_text.contains("results waiting"),
        "pane tree must not show 'result waiting' on plain-shell spawner: {tree_text}"
    );

    let view = h.app.agents_view(plexi_protocol::FleetFilter::All);
    assert!(
        view.tasks
            .iter()
            .flat_map(|t| &t.rows)
            .all(|r| r.pending_child_results_count == 0),
        "agents_view must not show pending child results badge for plain-shell spawner"
    );

    // Also verify that when an agent parent HAS a queued child result, viewing it
    // via PaneResultRead clears the pending_child_results count and badge.
    let agent_parent_id = h.add_focused_terminal();
    {
        let term = h.app.windows[0]
            .panes
            .get_mut(&agent_parent_id)
            .and_then(|p| p.as_terminal_mut())
            .expect("agent parent terminal");
        term.agent_role = Some("lead".into());
        term.agent_harness = Some("claude".into());
        term.pending_child_results
            .push(crate::workspace::QueuedChildResult {
                child_pane_id: worker_id,
                child_agent: "helper".into(),
                status: "completed".into(),
                summary: Some("helper finished".into()),
                result_json: r#"{"ok":true}"#.into(),
                finished_at_epoch_secs: 1,
            });
    }
    let read_reply = crate::testing::reply::expect("read-worker-result");
    h.inject_ipc(HostRequest::PaneResultRead {
        pane_id: worker_id,
        wait: false,
        timeout_secs: 0.0, turn: None,
        response_file: read_reply.clone(),
    });
    h.hidden_frame();
    let agent_parent_term = h.app.windows[0].panes[&agent_parent_id]
        .as_terminal()
        .expect("agent parent terminal");
    assert!(
        agent_parent_term.pending_child_results.is_empty(),
        "viewing result via PaneResultRead must clear pending_child_results on parent"
    );
}

#[test]
fn v1_interactive_agent_start_and_task_seeded_spawn_with_human_and_claude_provenance_and_lifecycle()
{
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let fake_home = tempfile::tempdir().expect("fake home");
    let profile_dir = fake_home.path().join(".plexi-alpha");
    std::fs::create_dir_all(&profile_dir).unwrap();
    let _profile_guard = crate::config::set_test_profile_dir(profile_dir.clone());

    // 1. Seed global `researcher` agent definition with [harness] and [permissions].
    let agent_dir = profile_dir.join("agents").join("researcher");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("AGENT.md"),
        "You are an interactive researcher persona.\n",
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.toml"),
        r#"[agent]
id = "researcher"
display_name = "Researcher"

[harness]
cli = "pi"
model = "openrouter/~z-ai/glm-flash-latest"

[permissions]
default_posture = "deny"
allow = ["pane.send"]
"#,
    )
    .unwrap();

    let proj_dir = fake_home.path().join("workspace").join("project");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let stops = vec![fake_home.path().to_path_buf()];

    let mut h = HostHarness::new();
    let human_shell = h.add_focused_terminal();

    // 2. Start-without-message with human parent provenance:
    // Calling `agent_start_payload` with `message: None` from `proj_dir`.
    let start_payload_no_msg =
        crate::cli::agent::agent_start_payload("researcher", &proj_dir, None, &stops)
            .expect("resolve agent start without message");

    assert!(start_payload_no_msg.get("command").is_none());
    assert!(start_payload_no_msg["task"].is_null());
    assert_eq!(start_payload_no_msg["ephemeral"], false);
    assert_eq!(start_payload_no_msg["role"], "researcher");

    // Spawn the start-without-message pane.
    let spawn_reply_1 = crate::testing::reply::expect("start-no-msg-spawn");
    let mut req_1 = start_payload_no_msg.clone();
    req_1["harness"] = serde_json::json!("pi");
    req_1["command"] = serde_json::Value::String("sleep 30".to_string());
    req_1["response_file"] = serde_json::Value::String(spawn_reply_1.clone());
    h.inject_in_process(serde_json::from_value(req_1).unwrap());
    h.hidden_frame();

    let spawn_resp_1 = crate::testing::reply::json(&spawn_reply_1);
    assert_eq!(spawn_resp_1["ok"], true);
    let start_pane_id = spawn_resp_1["pane_id"].as_u64().unwrap();
    assert_eq!(
        spawn_resp_1["spawned_by"], "human",
        "human parent must yield spawned_by=human"
    );

    let term_1 = h.app.windows[0].panes[&start_pane_id]
        .as_terminal()
        .unwrap();
    assert_eq!(term_1.spawned_by.as_deref(), Some("human"));
    assert_eq!(term_1.spawned_by_badge().as_deref(), Some("spawned by you"));
    assert_eq!(term_1.agent_role.as_deref(), Some("researcher"));
    assert_eq!(term_1.agent_harness.as_deref(), Some("pi"));
    assert!(
        !term_1.ephemeral,
        "interactive start pane must not be ephemeral"
    );

    // 3. Claude parent provenance:
    // Spawn a parent agent running Claude (`role: "claude-code"`).
    let spawn_claude_reply = crate::testing::reply::expect("spawn-claude");
    h.inject_from_pane(
        human_shell,
        HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "claude-code".into(),
            harness: "claude".into(),
            command: "sleep 30".into(),
            task: Some("Coordinate security audit".into()),
            subcontext: None,
            ephemeral: Some(false),
            name: None,
            cwd: Some(proj_dir.to_string_lossy().into_owned()),
            worktree: None,
            result_schema: None,
            initial_slots: vec![],
            focus: false,
            response_file: spawn_claude_reply.clone(),
        },
    );
    h.hidden_frame();
    let claude_resp = crate::testing::reply::json(&spawn_claude_reply);
    assert_eq!(claude_resp["ok"], true);
    let claude_pane = claude_resp["pane_id"].as_u64().unwrap();
    assert_eq!(claude_resp["spawned_by"], format!("pane:{human_shell}"));

    // Task-seeded interactive spawn from Claude parent:
    let spawn_payload = crate::cli::agent::agent_spawn_payload(
        "researcher",
        &proj_dir,
        Some("Audit token lifetimes"),
        None,
        Some(false),
        &stops,
    )
    .expect("resolve agent spawn with task");

    assert!(spawn_payload.get("command").is_none());
    assert_eq!(spawn_payload["task"], "Audit token lifetimes");

    let spawn_reply_2 = crate::testing::reply::expect("spawn-claude-child");
    let mut req_2 = spawn_payload.clone();
    req_2["harness"] = serde_json::json!("pi");
    req_2["command"] = serde_json::Value::String("sleep 30".to_string());
    req_2["response_file"] = serde_json::Value::String(spawn_reply_2.clone());
    h.inject_from_pane(claude_pane, serde_json::from_value(req_2).unwrap());
    h.hidden_frame();

    let spawn_resp_2 = crate::testing::reply::json(&spawn_reply_2);
    assert_eq!(spawn_resp_2["ok"], true);
    let child_pane_id = spawn_resp_2["pane_id"].as_u64().unwrap();
    assert_eq!(
        spawn_resp_2["spawned_by"], "agent:claude-code",
        "Claude parent must yield spawned_by=agent:claude-code"
    );

    let term_2 = h.app.windows[0].panes[&child_pane_id]
        .as_terminal()
        .unwrap();
    assert_eq!(term_2.spawned_by.as_deref(), Some("agent:claude-code"));
    assert_eq!(
        term_2.spawned_by_badge().as_deref(),
        Some("spawned by claude-code")
    );
    assert_eq!(term_2.parent_pane_id, Some(claude_pane));

    // 4. One bounded wait before completion: blocks while child is running.
    let wait_reply = crate::testing::reply::expect("wait-child");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![child_pane_id],
        timeout_secs: 30.0,
        response_file: wait_reply.clone(),
    });
    h.hidden_frame();
    assert!(
        !crate::testing::reply::answered(&wait_reply),
        "AgentWait must block until child finishes"
    );

    // 5. Child calls `AgentDone` with structured result and summary:
    let done_reply = crate::testing::reply::expect("child-done");
    h.inject_ipc(HostRequest::AgentDone {
        pane_id: child_pane_id,
        result: Some(serde_json::json!({"status": "passed", "vulnerabilities": 0}).to_string()),
        summary: Some("Token lifetime audit passed cleanly".to_string()),
        response_file: done_reply.clone(),
    });
    h.hidden_frame();

    let done_resp = crate::testing::reply::json(&done_reply);
    assert_eq!(done_resp["ok"], true);

    // Bounded wait unblocks and returns the result:
    let wait_resp = crate::testing::reply::json(&wait_reply);
    assert_eq!(wait_resp["ok"], true);
    let results = wait_resp["results"].as_array().expect("results array");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["pane_id"], child_pane_id);
    assert_eq!(results[0]["summary"], "Token lifetime audit passed cleanly");
    assert_eq!(results[0]["result"]["status"], "passed");
    assert_eq!(results[0]["result"]["vulnerabilities"], 0);

    // 6. Verify result persistence on disk:
    let result_md_path =
        std::path::PathBuf::from(done_resp["result_path"].as_str().expect("result_path"));
    let result_json_path =
        std::path::PathBuf::from(done_resp["json_path"].as_str().expect("json_path"));
    assert!(
        result_md_path.exists(),
        "RESULT.md must exist at {}",
        result_md_path.display()
    );
    assert!(
        result_json_path.exists(),
        "result.json must exist at {}",
        result_json_path.display()
    );

    let result_md = std::fs::read_to_string(&result_md_path).expect("read RESULT.md");
    assert!(result_md.contains("Token lifetime audit passed cleanly"));
    assert!(result_md.contains("\"status\": \"passed\""));

    let result_json = std::fs::read_to_string(&result_json_path).expect("read result.json");
    let json_val: serde_json::Value =
        serde_json::from_str(&result_json).expect("valid json in result.json");
    assert_eq!(json_val["status"], "passed");
    assert_eq!(json_val["vulnerabilities"], 0);

    // 7. Interactive child transitions to Idle on done:
    let term_child_after = h.app.windows[0].panes[&child_pane_id]
        .as_terminal()
        .unwrap();
    assert_eq!(
        term_child_after.agent.as_ref().map(|a| a.state.clone()),
        Some(plexi_protocol::AgentState::Idle),
        "interactive agent pane transitions to Idle on done"
    );

    // 8. Closing child pane: result remains readable via AgentWait.
    let close_reply = crate::testing::reply::expect("close-child");
    h.inject_ipc(HostRequest::ClosePane {
        pane_id: child_pane_id,
        response_file: Some(close_reply),
    });
    h.hidden_frame();
    assert!(h.app.find_pane_in_any_window(child_pane_id).is_none());

    let wait_after_close = crate::testing::reply::expect("wait-after-close");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![child_pane_id],
        timeout_secs: 5.0,
        response_file: wait_after_close.clone(),
    });
    h.hidden_frame();
    let wait_closed_resp = crate::testing::reply::json(&wait_after_close);
    assert_eq!(wait_closed_resp["ok"], true);
    assert_eq!(wait_closed_resp["results"][0]["result"]["status"], "passed");

    // 9. Closing an interactive start-without-message pane before `agent done`
    // persists the host-synthesized unreported exit for the bounded wait.
    let start_close_wait = crate::testing::reply::expect("wait-start-closed-without-done");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![start_pane_id],
        timeout_secs: 30.0,
        response_file: start_close_wait.clone(),
    });
    h.hidden_frame();
    assert!(
        !crate::testing::reply::answered(&start_close_wait),
        "AgentWait must block until the interactive start pane closes"
    );

    let start_close_reply = crate::testing::reply::expect("close-start-without-done");
    h.inject_ipc(HostRequest::ClosePane {
        pane_id: start_pane_id,
        response_file: Some(start_close_reply),
    });
    h.hidden_frame();
    assert!(h.app.find_pane_in_any_window(start_pane_id).is_none());
    let start_closed_wait = crate::testing::reply::json(&start_close_wait);
    assert_eq!(start_closed_wait["ok"], true);
    assert_eq!(start_closed_wait["results"][0]["pane_id"], start_pane_id);
    assert_eq!(
        start_closed_wait["results"][0]["status"],
        "exited_unreported"
    );
    assert_eq!(
        start_closed_wait["results"][0]["summary"], "pane closed without agent done",
        "a closed interactive pane without agent done must retain the synthesized exit reason"
    );

    // 10. A task-seeded interactive child whose harness reports a nonzero exit
    // persists `failed` and resolves the same bounded wait with the failure.
    let failed_spawn_payload = crate::cli::agent::agent_spawn_payload(
        "researcher",
        &proj_dir,
        Some("Exercise nonzero lifecycle"),
        None,
        Some(false),
        &stops,
    )
    .expect("resolve task-seeded spawn for failed lifecycle");
    let failed_spawn_reply = crate::testing::reply::expect("spawn-failed-child");
    let mut failed_request = failed_spawn_payload;
    failed_request["harness"] = serde_json::json!("pi");
    failed_request["command"] = serde_json::Value::String("sleep 30".to_string());
    failed_request["response_file"] = serde_json::Value::String(failed_spawn_reply.clone());
    h.inject_in_process(serde_json::from_value(failed_request).unwrap());
    h.hidden_frame();
    let failed_child_pane_id = crate::testing::reply::json(&failed_spawn_reply)["pane_id"]
        .as_u64()
        .expect("failed child pane id");

    let failed_wait = crate::testing::reply::expect("wait-failed-child");
    h.inject_ipc(HostRequest::AgentWait {
        pane_ids: vec![failed_child_pane_id],
        timeout_secs: 30.0,
        response_file: failed_wait.clone(),
    });
    h.hidden_frame();
    assert!(
        !crate::testing::reply::answered(&failed_wait),
        "AgentWait must block until the failed child reports its harness exit"
    );

    h.inject_ipc(HostRequest::SetAgentState {
        pane_id: failed_child_pane_id,
        state: plexi_protocol::AgentState::Failed,
        agent: "pi".to_string(),
        detail: Some("harness exited with code 7 without agent done".to_string()),
        session_id: None,
        event: Some("HarnessExit".to_string()),
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();

    let failed_wait_response = crate::testing::reply::json(&failed_wait);
    assert_eq!(failed_wait_response["ok"], true);
    assert_eq!(
        failed_wait_response["results"][0]["pane_id"],
        failed_child_pane_id
    );
    assert_eq!(failed_wait_response["results"][0]["status"], "failed");
    assert!(
        failed_wait_response["results"][0]["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("code 7")),
        "failed result must retain the nonzero harness exit detail: {failed_wait_response}"
    );
    let failed_child = h.app.windows[0].panes[&failed_child_pane_id]
        .as_terminal()
        .expect("failed child terminal");
    assert_eq!(
        failed_child.agent.as_ref().map(|agent| agent.state.clone()),
        Some(plexi_protocol::AgentState::Failed),
        "nonzero harness exit must persist Failed on the interactive task child"
    );
}
