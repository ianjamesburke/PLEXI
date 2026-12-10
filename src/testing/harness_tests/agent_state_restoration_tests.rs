use super::*;
use crate::host::context::{Context, ContextName};
use crate::workspace::{SavedAgentSession, SavedPane, SavedPaneKind, SavedWindow, WorkspaceFile};
use plexi_protocol::{AgentBlockedReason, AgentState, HostRequest};
use std::collections::HashMap;
use std::path::PathBuf;

fn single_pane_tree(pane_id: u64) -> (egui_tiles::Tree<u64>, egui_tiles::TileId) {
    let mut tiles = egui_tiles::Tiles::default();
    let root = tiles.insert_pane(pane_id);
    (egui_tiles::Tree::new("test_tree", root, tiles), root)
}

#[cfg(unix)]
fn record_launch_commands(dir: &std::path::Path) -> crate::host::shell::TestShellOverrideGuard {
    use std::os::unix::fs::PermissionsExt as _;

    let script = dir.join("record-launch.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nif [ \"$#\" -eq 3 ]; then\n  out=\"${0%/*}/launch-${PLEXI_PANE_ID}\"\n  printf '%s' \"$3\" > \"$out.tmp\"\n  /bin/mv \"$out.tmp\" \"$out\"\nfi\nexec /bin/cat >/dev/null\n",
    )
    .expect("write recording shell");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make recording shell executable");
    crate::host::shell::set_test_shell_override(script.to_string_lossy())
}

#[cfg(unix)]
fn recorded_launch_command(dir: &std::path::Path, pane_id: u64) -> String {
    let path = dir.join(format!("launch-{pane_id}"));
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
    loop {
        match std::fs::read_to_string(&path) {
            Ok(command) => return command,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "shell did not record launch"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => panic!("could not read recorded launch: {error}"),
        }
    }
}

#[cfg(unix)]
fn assert_claude_resume_hooks(command: &str, session_id: &str) {
    let (_, args) = command
        .split_once("claude --settings ")
        .unwrap_or_else(|| panic!("expected Claude settings in {command}"));
    // Reopen quotes the launch as a shell script. Standby types it directly.
    let (settings, args) = args
        .strip_prefix("'\\''")
        .and_then(|rest| rest.split_once("'\\'' "))
        .or_else(|| {
            args.strip_prefix('\'')
                .and_then(|rest| rest.split_once("' "))
        })
        .unwrap_or_else(|| panic!("expected inline Claude settings in {command}"));
    assert!(args.starts_with(&format!("--resume {session_id}")));
    let json: serde_json::Value = serde_json::from_str(settings).expect("parse Claude settings");
    assert_eq!(
        json["hooks"]["SubagentStop"][0]["hooks"][0]["command"],
        crate::cli::agent::agent_state_script_path()
            .to_str()
            .unwrap()
    );
    assert_claude_question_permission_hook(&json);
}

#[test]
#[cfg(unix)]
fn claude_reopen_launch_includes_question_hooks() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let tmp = tempfile::tempdir().expect("tempdir");
    let _shell = record_launch_commands(tmp.path());
    let mut h = HostHarness::new();
    h.add_focused_terminal();
    let sid = "sess-claude-reopen";
    let mut record = researcher_history_record(tmp.path(), sid, "claude");
    record.config_name = None;
    crate::workspace::append_agent_history_to(h.profile_dir(), &record)
        .expect("seed closed Claude run");
    let reply = crate::testing::reply::expect("agent-reopen");
    h.inject_in_process(HostRequest::AgentReopen {
        query: record.run_id,
        subcontext: None,
        response_file: reply.clone(),
    });
    h.hidden_frame();

    let reply = crate::testing::reply::json(&reply);
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["command"], format!("claude --resume {sid}"));
    let pane_id = reply["pane_id"].as_u64().expect("reopened pane id");
    assert_claude_resume_hooks(&recorded_launch_command(tmp.path(), pane_id), sid);
}

#[test]
fn workspace_dirty_triggers_on_session_id_state_and_slot_mutations_and_builds_saved_agent_session()
{
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();

    // The frame that drains a request also runs the debounced save, which
    // clears the flag once the host is a second old. Hold the save so the
    // flag shows only the mutation, however long the frames take.
    h.app.last_workspace_save = std::time::Instant::now() + std::time::Duration::from_secs(3600);
    h.app.workspace_dirty = false;
    h.inject_ipc(HostRequest::SetAgentState {
        pane_id,
        state: AgentState::Working,
        agent: "claude".to_string(),
        detail: Some("Edit: src/workspace/mod.rs".to_string()),
        session_id: Some("sess-claude-0803".to_string()),
        event: Some("PreToolUse".to_string()),
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();
    assert!(
        h.app.workspace_dirty,
        "capturing a new session_id or state transition must mark workspace dirty immediately"
    );

    h.app.workspace_dirty = false;
    let slot_resp = crate::testing::reply::expect("slot-write");
    h.inject_ipc(HostRequest::SlotWrite {
        pane_id,
        slot_name: "status".to_string(),
        content: b"impl:working".to_vec(),
        append: false,
        replace: true,
        response_file: slot_resp,
    });
    h.hidden_frame();
    assert!(
        h.app.workspace_dirty,
        "mutating pane slots must mark workspace dirty immediately"
    );

    let term = h.app.windows[0].panes[&pane_id]
        .as_terminal()
        .expect("terminal pane");
    let saved = term
        .build_saved_agent_session()
        .expect("saved agent session");
    assert_eq!(saved.harness, "claude");
    assert_eq!(saved.session_id.as_deref(), Some("sess-claude-0803"));
    assert_eq!(saved.last_state, AgentState::Working);
    assert_eq!(
        saved.last_detail.as_deref(),
        Some("Edit: src/workspace/mod.rs")
    );
    assert!(term.slots.contains_key("status"));
}

#[test]
fn lazy_standby_startup_restores_active_interrupted_skips_completed_ephemeral_and_keeps_background_standby(
) {
    let profile_dir = tempfile::tempdir().expect("profile_dir");
    let recorded_memory = profile_dir
        .path()
        .canonicalize()
        .unwrap()
        .join("shared/agent_memory/lead");
    let tmp = tempfile::tempdir().expect("tempdir");
    let claude_store = tmp.path().join("claude-projects");
    std::fs::create_dir_all(claude_store.join("-proj")).unwrap();
    std::fs::write(
        claude_store.join("-proj").join("sess-active-10.jsonl"),
        "{}\n",
    )
    .unwrap();
    let _claude_guard = crate::cli::agent::set_test_claude_projects_dir(claude_store);
    for (role, harness) in [("lead", "claude"), ("worker", "codex")] {
        let agent_dir = profile_dir.path().join("agents").join(role);
        std::fs::create_dir_all(&agent_dir).expect("create agent definition");
        std::fs::write(
            agent_dir.join("AGENT.md"),
            "Resume with the configured flags.",
        )
        .expect("write agent persona");
        std::fs::write(
            agent_dir.join("settings.toml"),
            format!(
                "[agent]\nid = \"{role}\"\ndisplay_name = \"{role}\"\n\n[harness]\ncli = \"{harness}\"\nflags = [\"--verbose\"]\n"
            ),
        )
        .expect("write agent settings");
    }
    let shadow = crate::agent::workspace_agents_dir(tmp.path()).join("lead");
    std::fs::create_dir_all(&shadow).unwrap();
    for file in ["AGENT.md", "settings.toml"] {
        std::fs::copy(
            profile_dir.path().join("agents/lead").join(file),
            shadow.join(file),
        )
        .unwrap();
    }
    let slot_file = tmp.path().join("question.txt");
    std::fs::write(&slot_file, "Need API schema clarification").unwrap();
    let mut bg_slots = HashMap::new();
    bg_slots.insert("question".to_string(), slot_file.clone());

    let (active_tree, active_root) = single_pane_tree(10);
    let (bg_tree, bg_root) = single_pane_tree(20);
    let (ephemeral_tree, ephemeral_root) = single_pane_tree(30);

    let ws = WorkspaceFile {
        assistant_tool_modes: Default::default(),
        version: 3,
        strips: Default::default(),
        conjoined_contexts: Default::default(),
        active_context: 0,
        sidebar_visible: true,
        next_pane_id: 40,
        contexts: vec![
            Context {
                name: ContextName::custom("active-ctx"),
                root: tmp.path().to_path_buf(),
                description: None,
                context_id: 1,
                parent_id: None,
                depth: 0,
                parked: false,
            },
            Context {
                name: ContextName::custom("bg-subctx"),
                root: tmp.path().to_path_buf(),
                description: None,
                context_id: 2,
                parent_id: Some(1),
                depth: 1,
                parked: false,
            },
            Context {
                name: ContextName::custom("ephemeral-done-subctx"),
                root: tmp.path().to_path_buf(),
                description: None,
                context_id: 3,
                parent_id: Some(1),
                depth: 1,
                parked: false,
            },
        ],
        windows: vec![
            SavedWindow {
                name: "main".to_string(),
                path: tmp.path().to_path_buf(),
                tree: active_tree,
                panes: vec![
                    SavedPane {
                        authority: None,
                        id: 10,
                        kind: SavedPaneKind::Terminal,
                        cwd: tmp.path().to_path_buf(),
                        name: Some("lead-claude".to_string()),
                        plugin_id: None,
                        plugin_state: None,
                        heartbeat: None,
                        runtime_kind: None,
                        launch: None,
                        slots: HashMap::new(),
                        agent_session: Some(SavedAgentSession {
                            fleet_result: None,
                            fleet_seen: false,
                            fleet_dismissed: false,
                            fleet_done_unseen: false,
                            fleet_since: 0,
                            last_interaction_at: 0,
                            harness: "claude".to_string(),
                            config_name: Some("lead".to_string()),
                            claude_memory: Some(
                                serde_json::from_value(
                                    serde_json::json!({"scope": "global", "agent_id": "lead"}),
                                )
                                .unwrap(),
                            ),
                            definition_source: None,
                            permission_posture: None,
                            session_id: Some("sess-active-10".to_string()),
                            last_state: AgentState::Working,
                            last_blocked_reason: None,
                            last_detail: Some("Cargo test running".to_string()),
                            parent_pane_id: None,
                            spawned_by: None,
                            pending_child_results: Vec::new(),
                            ephemeral: false,
                            tail_preview: Some(
                                "Compiling plexi v0.9.0\nRunning tests...".to_string(),
                            ),
                            turn_since_completed: false,
                            standby_scrollback_tail: None,
                        }),
                    },
                    SavedPane {
                        authority: None,
                        id: 11,
                        kind: SavedPaneKind::Portal { context_id: 2 },
                        cwd: PathBuf::new(),
                        name: None,
                        plugin_id: None,
                        plugin_state: None,
                        heartbeat: None,
                        runtime_kind: None,
                        launch: None,
                        slots: HashMap::new(),
                        agent_session: None,
                    },
                    SavedPane {
                        authority: None,
                        id: 12,
                        kind: SavedPaneKind::Portal { context_id: 3 },
                        cwd: PathBuf::new(),
                        name: None,
                        plugin_id: None,
                        plugin_state: None,
                        heartbeat: None,
                        runtime_kind: None,
                        launch: None,
                        slots: HashMap::new(),
                        agent_session: None,
                    },
                ],
                focused_pane: Some(active_root),
                grid_x: 0,
                grid_y: 0,
                window_id: 1,
                context_id: 1,
            },
            SavedWindow {
                name: "bg".to_string(),
                path: tmp.path().to_path_buf(),
                tree: bg_tree,
                panes: vec![SavedPane {
                    authority: None,
                    id: 20,
                    kind: SavedPaneKind::Terminal,
                    cwd: tmp.path().to_path_buf(),
                    name: Some("worker-codex".to_string()),
                    plugin_id: None,
                    plugin_state: None,
                    heartbeat: None,
                    runtime_kind: None,
                    launch: None,
                    slots: bg_slots,
                    agent_session: Some(SavedAgentSession {
                        fleet_result: None,
                        fleet_seen: false,
                        fleet_dismissed: false,
                        fleet_done_unseen: false,
                        fleet_since: 0,
                        last_interaction_at: 0,
                        harness: "codex".to_string(),
                        config_name: Some("worker".to_string()),
                        claude_memory: None,
                        definition_source: None,
                        permission_posture: None,
                        session_id: Some("thread-bg-20".to_string()),
                        last_state: AgentState::Blocked,
                        last_blocked_reason: Some(AgentBlockedReason::Unknown),
                        last_detail: Some("Need API schema clarification".to_string()),
                        parent_pane_id: Some(10),
                        spawned_by: None,
                        pending_child_results: Vec::new(),
                        ephemeral: false,
                        tail_preview: Some("Waiting on parent answer".to_string()),
                        turn_since_completed: false,
                        standby_scrollback_tail: Some(vec![
                            "Waiting on parent answer".to_string(),
                            "".to_string(),
                            "Press Enter when ready".to_string(),
                        ]),
                    }),
                }],
                focused_pane: Some(bg_root),
                grid_x: 0,
                grid_y: 0,
                window_id: 2,
                context_id: 2,
            },
            SavedWindow {
                name: "done".to_string(),
                path: tmp.path().to_path_buf(),
                tree: ephemeral_tree,
                panes: vec![SavedPane {
                    authority: None,
                    id: 30,
                    kind: SavedPaneKind::Terminal,
                    cwd: tmp.path().to_path_buf(),
                    name: Some("ephemeral-pi".to_string()),
                    plugin_id: None,
                    plugin_state: None,
                    heartbeat: None,
                    runtime_kind: None,
                    launch: None,
                    slots: HashMap::new(),
                    agent_session: Some(SavedAgentSession {
                        fleet_result: None,
                        fleet_seen: false,
                        fleet_dismissed: false,
                        fleet_done_unseen: false,
                        fleet_since: 0,
                        last_interaction_at: 0,
                        harness: "pi".to_string(),
                        config_name: Some("scout".to_string()),
                        claude_memory: None,
                        definition_source: None,
                        permission_posture: None,
                        session_id: Some("pi-done-30".to_string()),
                        last_state: AgentState::Completed,
                        last_blocked_reason: None,
                        last_detail: Some("Finished scouting".to_string()),
                        parent_pane_id: Some(10),
                        spawned_by: None,
                        pending_child_results: Vec::new(),
                        ephemeral: true,
                        tail_preview: Some("Done.".to_string()),
                        turn_since_completed: false,
                        standby_scrollback_tail: None,
                    }),
                }],
                focused_pane: Some(ephemeral_root),
                grid_x: 0,
                grid_y: 0,
                window_id: 3,
                context_id: 3,
            },
        ],
        context_active_window: HashMap::from([(1, 1), (2, 2), (3, 3)]),
    }
    .with_strips_from_windows();

    ws.save_to(profile_dir.path()).expect("save workspace");
    #[cfg(unix)]
    let _shell = record_launch_commands(tmp.path());
    let mut h = HostHarness::from_profile_dir(profile_dir.path());

    // 1. Ephemeral Completed pane (30) and its empty sub-context (3) + portal (12) are pruned.
    assert!(
        h.app.find_pane_in_any_window(30).is_none(),
        "ephemeral Completed worker pane must not respawn on startup"
    );
    assert!(
        h.app.router.position(|c| c.context_id == 3).is_none(),
        "sub-context containing only ephemeral Completed workers must be pruned on restore"
    );
    assert!(
        h.app.find_pane_in_any_window(12).is_none(),
        "PortalPane targeting pruned ephemeral sub-context must be removed"
    );

    // 2. Active-context pane (10) auto-resumed with its configured custom flags.
    //    and transitioned from mid-turn `Working` to `Interrupted` with its tail_preview.
    let active_term = h.app.windows[0].panes[&10]
        .as_terminal()
        .expect("active terminal 10");
    assert!(
        !active_term.is_standby(),
        "active context pane must auto-resume"
    );
    // Stint 1396: the auto-resume launch is recorded at restore, so the
    // agent counts as running before any activity tick has seen it.
    assert!(
        active_term.agent_launch.is_some(),
        "auto-resume records its launch"
    );
    assert_eq!(h.app.running_named_agent_pane("lead"), Some(10));
    assert_claude_memory_command(
        active_term.last_resumed_command.as_deref().unwrap(),
        &recorded_memory,
        " --verbose --append-system-prompt '<AGENT.md>' --resume sess-active-10",
    );
    assert!(recorded_memory.is_dir());
    assert!(!tmp.path().join(".plexi/agent_memory/lead").exists());
    #[cfg(unix)]
    {
        let launch = recorded_launch_command(tmp.path(), 10);
        let (command, _) = launch
            .split_once("; exec ")
            .expect("interactive shell suffix");
        let (definition, _) =
            crate::cli::agent::resolve_agent_definition_in("lead", profile_dir.path(), None)
                .unwrap();
        let instructions = format!(
            "Resume with the configured flags.\n\n{}",
            crate::cli::agent::format_worker_contract(&definition, None)
        )
        .replace('\'', "'\\''");
        assert_claude_memory_command(
            command,
            &recorded_memory,
            &format!(" --verbose --append-system-prompt '{instructions}' --resume sess-active-10"),
        );
    }
    assert_eq!(
        active_term.agent.as_ref().map(|a| &a.state),
        Some(&AgentState::Interrupted),
        "mid-turn Working pane must restore as Interrupted"
    );
    assert_eq!(
        active_term.tail_preview.as_deref(),
        Some("Compiling plexi v0.9.0\nRunning tests...")
    );

    // 3. Background sub-context pane (20) is in lightweight `[Plexi Standby]` with slots,
    //    Blocked state, and parent PortalPane (11) rolled up to `ContextStatus::Blocked`.
    let bg_win_idx = h
        .app
        .find_pane_in_any_window(20)
        .expect("background pane 20")
        .0;
    let bg_term = h.app.windows[bg_win_idx].panes[&20]
        .as_terminal()
        .expect("background terminal 20");
    assert!(
        bg_term.is_standby(),
        "background context agent pane must restore in Standby under restore_mode = lazy"
    );
    let banner = bg_term.standby_banner().expect("standby banner");
    assert!(
        banner.contains("[Plexi Standby] worker-codex ·"),
        "{banner}"
    );
    assert!(
        banner.contains("codex · resumes session thread-bg-20 (blocked)"),
        "{banner}"
    );
    assert!(banner.contains("[Enter] resume"), "{banner}");
    assert!(!banner.contains("untracked"), "{banner}");
    assert_eq!(
        bg_term
            .standby_session
            .as_ref()
            .and_then(|session| session.standby_scrollback_tail.as_ref())
            .expect("saved standby tail"),
        &vec![
            "Waiting on parent answer".to_string(),
            "".to_string(),
            "Press Enter when ready".to_string(),
        ]
    );
    assert_eq!(bg_term.slots.get("question"), Some(&slot_file));
    assert_eq!(
        bg_term.agent.as_ref().map(|a| &a.state),
        Some(&AgentState::Blocked)
    );

    let portal_state = match &h.app.windows[0].panes[&11] {
        crate::host::pane::Pane::Portal(p) => {
            p.context_state.as_ref().expect("portal 11 context_state")
        }
        _ => panic!("expected PortalPane 11"),
    };
    assert_eq!(
        portal_state.status,
        plexi_protocol::ContextStatus::Blocked,
        "Standby child pane's Blocked state must roll up onto parent PortalPane immediately on restore"
    );

    // 4. Focus moves onto Standby without launching its agent.
    h.app.reconcile_focus_logging(std::time::Duration::ZERO);
    h.app.active_window = bg_win_idx;
    h.app.windows[bg_win_idx].navigate_to(bg_root);
    h.app.reconcile_focus_logging(std::time::Duration::ZERO);
    assert!(
        h.app.windows[bg_win_idx].panes[&20]
            .as_terminal()
            .expect("background terminal after focus")
            .is_standby(),
        "focus must not resume a Standby pane"
    );

    // 5. Explicit pane input resumes it via its Harness Adapter.
    let send_resp = crate::testing::reply::expect("send-standby");
    h.inject_ipc(HostRequest::SendToPane {
        generated_operation_id: false,
        pane_id: 20,
        text: "Use BTreeMap\n".to_string(),
        submit: false,
        paste: false,
        response_file: Some(send_resp),
        operation_id: None,
    });
    h.hidden_frame();

    let bg_term_after = h.app.windows[bg_win_idx].panes[&20]
        .as_terminal()
        .expect("background terminal 20 after send");
    assert!(
        !bg_term_after.is_standby(),
        "sending input to a Standby pane must resume it immediately"
    );
    assert_eq!(
        bg_term_after.last_resumed_command.as_deref(),
        Some(
            "codex --verbose --sandbox workspace-write -c 'sandbox_workspace_write.network_access=true' -c 'developer_instructions=<AGENT.md>' resume thread-bg-20"
        )
    );
    // Stint 1396: the wake records its launch, so the agent stays running
    // between leaving Standby and the first tick that sees it.
    assert!(
        bg_term_after.agent_launch.is_some(),
        "a Standby wake records its launch"
    );
    assert_eq!(h.app.running_named_agent_pane("worker"), Some(20));
}

#[test]
fn enter_resumes_a_standby_pane() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    let cwd = tempfile::tempdir().expect("cwd");
    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .expect("terminal pane")
        .as_terminal_mut()
        .expect("terminal pane");
    terminal.standby_cwd = Some(cwd.path().to_path_buf());
    terminal.standby_session = Some(SavedAgentSession {
        fleet_result: None,
        fleet_seen: false,
        fleet_done_unseen: false,
        fleet_dismissed: false,
        fleet_since: 0,
        last_interaction_at: 0,
        harness: "codex".to_string(),
        config_name: Some("worker".to_string()),
        claude_memory: None,
        definition_source: None,
        permission_posture: None,
        session_id: Some("thread-enter".to_string()),
        last_state: AgentState::Idle,
        last_blocked_reason: None,
        last_detail: None,
        parent_pane_id: None,
        spawned_by: None,
        pending_child_results: Vec::new(),
        ephemeral: false,
        tail_preview: None,
        turn_since_completed: false,
        standby_scrollback_tail: Some(vec!["saved line".to_string()]),
    });

    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "enter".to_string(),
        response_file: None,
    });
    h.hidden_frame();

    let terminal = h.app.windows[0].panes[&pane_id]
        .as_terminal()
        .expect("terminal pane after Enter");
    assert!(!terminal.is_standby(), "Enter must dismiss Standby");
    assert_eq!(
        terminal.last_resumed_command.as_deref(),
        Some("codex --sandbox workspace-write -c 'sandbox_workspace_write.network_access=true' resume thread-enter")
    );
}

#[test]
#[cfg(unix)]
fn claude_standby_wake_sends_question_hooks_to_pty() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let _shell = record_launch_commands(tmp.path());
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    let sid = "sess-claude-standby";
    let store = tmp.path().join("claude-projects");
    std::fs::create_dir_all(store.join("-proj")).expect("create test project");
    std::fs::write(store.join("-proj").join(format!("{sid}.jsonl")), "{}\n")
        .expect("seed Claude transcript");
    let _claude_guard = crate::cli::agent::set_test_claude_projects_dir(store);
    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .and_then(Pane::as_terminal_mut)
        .expect("terminal pane");
    terminal.standby_session = Some(
        serde_json::from_value(serde_json::json!({
            "harness": "claude", "session_id": sid, "last_state": AgentState::Idle,
        }))
        .expect("saved Claude session"),
    );
    terminal.backend.enable_input_tap();
    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "enter".to_string(),
        response_file: None,
    });
    h.hidden_frame();

    let command = String::from_utf8(h.terminal_backend(pane_id).take_input_tap())
        .expect("resume command is UTF-8");
    assert_claude_resume_hooks(&command, sid);
}

#[test]
fn standby_wake_with_claude_session_lacking_transcript_launches_bare_and_clears_id() {
    let claude_store = tempfile::tempdir().expect("claude store");
    let _claude_guard =
        crate::cli::agent::set_test_claude_projects_dir(claude_store.path().to_path_buf());
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    let cwd = tempfile::tempdir().expect("cwd");
    h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .expect("terminal pane")
        .as_terminal_mut()
        .expect("terminal pane")
        .standby_cwd = Some(cwd.path().to_path_buf());
    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .and_then(|p| p.as_terminal_mut())
        .expect("terminal pane");
    terminal.agent_session_id = Some("9faadb29-no-transcript".to_string());
    terminal.standby_session = Some(SavedAgentSession {
        fleet_result: None,
        fleet_seen: false,
        fleet_done_unseen: false,
        fleet_dismissed: false,
        fleet_since: 0,
        last_interaction_at: 0,
        harness: "claude".to_string(),
        config_name: None,
        claude_memory: None,
        definition_source: None,
        permission_posture: None,
        session_id: Some("9faadb29-no-transcript".to_string()),
        last_state: AgentState::Idle,
        last_blocked_reason: None,
        last_detail: None,
        parent_pane_id: None,
        spawned_by: None,
        pending_child_results: Vec::new(),
        ephemeral: false,
        tail_preview: None,
        turn_since_completed: false,
        standby_scrollback_tail: Some(vec!["saved line".to_string()]),
    });

    h.inject_ipc(HostRequest::KeyPane {
        pane_id,
        key: "enter".to_string(),
        response_file: None,
    });
    h.hidden_frame();

    let terminal = h.app.windows[0].panes[&pane_id]
        .as_terminal()
        .expect("terminal pane after Enter");
    assert!(!terminal.is_standby(), "Enter must dismiss Standby");
    assert_eq!(terminal.last_resumed_command.as_deref(), Some("claude"));
    assert_eq!(terminal.agent_session_id, None, "dead id must be cleared");
}

#[test]
fn closing_agent_pane_appends_history_record_and_agent_reopen_spawns_resumed_session() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    let profile_dir = tempfile::tempdir().expect("profile_dir");
    let _profile_guard = crate::config::set_test_profile_dir(profile_dir.path().to_path_buf());
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let agent_dir = crate::config::config_dir().join("agents").join("auditor");
    std::fs::create_dir_all(&agent_dir).expect("create active auditor definition");
    std::fs::write(agent_dir.join("AGENT.md"), "Audit safely.")
        .expect("write active auditor persona");
    std::fs::write(
        agent_dir.join("settings.toml"),
        "[agent]\nid = \"auditor\"\ndisplay_name = \"auditor\"\n\n[harness]\ncli = \"pi\"\nflags = [\"--verbose\"]\n",
    )
    .expect("write active auditor settings");
    let master_pane = h.add_focused_terminal();

    let spawn_reply = crate::testing::reply::expect("spawn-worker");
    h.inject_from_pane(
        master_pane,
        HostRequest::AgentSpawn {
            anchor_pane: None,
            role: "auditor".into(),
            harness: "pi".into(),
            command: "sleep 30".into(),
            task: Some("Audit auth".into()),
            subcontext: None,
            ephemeral: Some(true),
            name: Some("auditor-worker".into()),
            cwd: Some(tmp.path().to_string_lossy().to_string()),
            worktree: None,
            result_schema: None,
            initial_slots: vec![("summary".into(), "Auth audit passed".into())],
            focus: false,
            response_file: spawn_reply.clone(),
        },
    );
    h.hidden_frame();
    let spawned = crate::testing::reply::json(&spawn_reply);
    let worker_id = spawned["pane_id"].as_u64().unwrap();

    h.inject_ipc(HostRequest::SetAgentState {
        pane_id: worker_id,
        state: AgentState::Completed,
        agent: "pi".into(),
        detail: Some("Auth audit passed".into()),
        session_id: Some("pi-sess-900".into()),
        event: Some("SessionEnd".into()),
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();

    // Close the worker pane and verify `agent_history.jsonl` captured the closed run.
    let close_reply = crate::testing::reply::expect("close-worker");
    h.inject_ipc(HostRequest::ClosePane {
        pane_id: worker_id,
        response_file: Some(close_reply),
    });
    h.hidden_frame();

    let records = crate::workspace::load_agent_history();
    assert_eq!(
        records.len(),
        1,
        "closing an agent pane must append 1 history record"
    );
    let rec = &records[0];
    assert_eq!(rec.pane_id, worker_id);
    assert_eq!(rec.harness, "pi");
    assert_eq!(rec.config_name.as_deref(), Some("auditor"));
    assert_eq!(rec.session_id.as_deref(), Some("pi-sess-900"));
    assert_eq!(rec.last_state, AgentState::Completed);
    assert!(rec.ephemeral);
    assert_eq!(rec.parent_pane_id, Some(master_pane));
    assert_eq!(rec.summary.as_deref(), Some("Auth audit passed"));
    assert!(rec.slots.contains_key("summary"));

    let fleet = h.app.agents_view(plexi_protocol::FleetFilter::All);
    assert!(
        fleet
            .tasks
            .iter()
            .flat_map(|t| &t.rows)
            .all(|r| r.pane_id != worker_id),
        "closed runs belong in history, not the live fleet"
    );
    h.app.mark_agent_seen(worker_id);
    let restored_history = crate::workspace::load_agent_history();
    assert_eq!(
        restored_history.len(),
        1,
        "seen updates replace the same run in the ledger projection"
    );
    assert!(restored_history[0].fleet_seen);

    // Reopen by session_id (`pi-sess-900`) via `HostRequest::AgentReopen`.
    let reopen_reply = crate::testing::reply::expect("reopen-worker");
    h.inject_in_process(HostRequest::AgentReopen {
        query: "pi-sess-900".into(),
        subcontext: None,
        response_file: reopen_reply.clone(),
    });
    h.hidden_frame();

    let reopened = crate::testing::reply::json(&reopen_reply);
    assert_eq!(reopened["ok"], true);
    assert_eq!(reopened["session_id"], "pi-sess-900");
    assert_eq!(reopened["harness"], "pi");
    // The caller composed this worker's command (`sleep 30`), so its
    // definition's flags and persona were never part of it.
    let expected = "pi --session pi-sess-900";
    assert_eq!(reopened["command"], expected);
    let new_pane_id = reopened["pane_id"].as_u64().unwrap();
    let reopened_term = h.app.windows[0].panes[&new_pane_id]
        .as_terminal()
        .expect("reopened terminal pane");
    assert_eq!(
        reopened_term.agent_session_id.as_deref(),
        Some("pi-sess-900")
    );
    assert_eq!(
        reopened_term.last_resumed_command.as_deref(),
        Some(expected)
    );
    assert!(reopened_term.slots.contains_key("summary"));
}

#[test]
fn pi_restore_and_standby_fall_back_to_bare_launch_until_session_file_exists_and_preserve_session_id_on_blank_report(
) {
    let profile_dir = tempfile::tempdir().expect("profile_dir");
    let tmp = tempfile::tempdir().expect("tempdir");
    let sessions_dir = tmp.path().join(".pi").join("agent").join("sessions");
    let proj_sessions = sessions_dir.join("--Users-test-workspace--");
    std::fs::create_dir_all(&proj_sessions).unwrap();
    let _pi_guard = crate::cli::agent::set_test_pi_sessions_dir(sessions_dir.clone());

    // Write a persisted Pi session file for pane 12 (`pi-persisted-12`).
    std::fs::write(
        proj_sessions.join("2026-10-17T05-00-00-000Z_pi-persisted-12.jsonl"),
        "{\"role\":\"user\",\"content\":\"hello\"}\n",
    )
    .unwrap();

    let mut active_tiles = egui_tiles::Tiles::default();
    let t10 = active_tiles.insert_pane(10);
    let t11 = active_tiles.insert_pane(11);
    let t12 = active_tiles.insert_pane(12);
    let active_root = active_tiles.insert_horizontal_tile(vec![t10, t11, t12]);
    let active_tree = egui_tiles::Tree::new("active_pi_tree", active_root, active_tiles);

    let mut bg_tiles = egui_tiles::Tiles::default();
    let t20 = bg_tiles.insert_pane(20);
    let t21 = bg_tiles.insert_pane(21);
    let bg_root = bg_tiles.insert_horizontal_tile(vec![t20, t21]);
    let bg_tree = egui_tiles::Tree::new("bg_pi_tree", bg_root, bg_tiles);

    let ws = WorkspaceFile {
        assistant_tool_modes: Default::default(),
        version: 3,
        strips: Default::default(),
        conjoined_contexts: Default::default(),
        active_context: 0,
        sidebar_visible: true,
        next_pane_id: 50,
        contexts: vec![
            Context {
                name: ContextName::custom("active-pi-ctx"),
                root: tmp.path().to_path_buf(),
                description: None,
                context_id: 1,
                parent_id: None,
                depth: 0,
                parked: false,
            },
            Context {
                name: ContextName::custom("bg-pi-subctx"),
                root: tmp.path().to_path_buf(),
                description: None,
                context_id: 2,
                parent_id: Some(1),
                depth: 1,
                parked: false,
            },
        ],
        windows: vec![
            SavedWindow {
                name: "main".to_string(),
                path: tmp.path().to_path_buf(),
                tree: active_tree,
                panes: vec![
                    // Pane 10: Pi agent pane with `session_id: None` -> bare `pi` launch.
                    SavedPane {
                        authority: None,
                        id: 10,
                        kind: SavedPaneKind::Terminal,
                        cwd: tmp.path().to_path_buf(),
                        name: Some("pi-no-sid".to_string()),
                        plugin_id: None,
                        plugin_state: None,
                        heartbeat: None,
                        runtime_kind: None,
                        launch: None,
                        slots: HashMap::new(),
                        agent_session: Some(SavedAgentSession {
                            fleet_result: None,
                            fleet_seen: false,
                            fleet_dismissed: false,
                            fleet_done_unseen: false,
                            fleet_since: 0,
                            last_interaction_at: 0,
                            harness: "pi".to_string(),
                            config_name: None,
                            claude_memory: None,
                            definition_source: None,
                            permission_posture: None,
                            session_id: None,
                            last_state: AgentState::Idle,
                            last_blocked_reason: None,
                            last_detail: None,
                            parent_pane_id: None,
                            spawned_by: None,
                            pending_child_results: Vec::new(),
                            ephemeral: false,
                            tail_preview: None,
                            turn_since_completed: false,
                            standby_scrollback_tail: None,
                        }),
                    },
                    // Pane 11: Pi agent pane with unpersisted `session_id` (no file on disk) -> bare `pi` launch.
                    SavedPane {
                        authority: None,
                        id: 11,
                        kind: SavedPaneKind::Terminal,
                        cwd: tmp.path().to_path_buf(),
                        name: Some("pi-missing-sid".to_string()),
                        plugin_id: None,
                        plugin_state: None,
                        heartbeat: None,
                        runtime_kind: None,
                        launch: None,
                        slots: HashMap::new(),
                        agent_session: Some(SavedAgentSession {
                            fleet_result: None,
                            fleet_seen: false,
                            fleet_dismissed: false,
                            fleet_done_unseen: false,
                            fleet_since: 0,
                            last_interaction_at: 0,
                            harness: "pi".to_string(),
                            config_name: None,
                            claude_memory: None,
                            definition_source: None,
                            permission_posture: None,
                            session_id: Some("pi-unpersisted-11".to_string()),
                            last_state: AgentState::Idle,
                            last_blocked_reason: None,
                            last_detail: None,
                            parent_pane_id: None,
                            spawned_by: None,
                            pending_child_results: Vec::new(),
                            ephemeral: false,
                            tail_preview: None,
                            turn_since_completed: false,
                            standby_scrollback_tail: None,
                        }),
                    },
                    // Pane 12: Pi agent pane with persisted `session_id` on disk -> `pi --session pi-persisted-12`.
                    SavedPane {
                        authority: None,
                        id: 12,
                        kind: SavedPaneKind::Terminal,
                        cwd: tmp.path().to_path_buf(),
                        name: Some("pi-persisted".to_string()),
                        plugin_id: None,
                        plugin_state: None,
                        heartbeat: None,
                        runtime_kind: None,
                        launch: None,
                        slots: HashMap::new(),
                        agent_session: Some(SavedAgentSession {
                            fleet_result: None,
                            fleet_seen: false,
                            fleet_dismissed: false,
                            fleet_done_unseen: false,
                            fleet_since: 0,
                            last_interaction_at: 0,
                            harness: "pi".to_string(),
                            config_name: None,
                            claude_memory: None,
                            definition_source: None,
                            permission_posture: None,
                            session_id: Some("pi-persisted-12".to_string()),
                            last_state: AgentState::Idle,
                            last_blocked_reason: None,
                            last_detail: None,
                            parent_pane_id: None,
                            spawned_by: None,
                            pending_child_results: Vec::new(),
                            ephemeral: false,
                            tail_preview: None,
                            turn_since_completed: false,
                            standby_scrollback_tail: None,
                        }),
                    },
                ],
                focused_pane: Some(t10),
                grid_x: 0,
                grid_y: 0,
                window_id: 1,
                context_id: 1,
            },
            SavedWindow {
                name: "bg".to_string(),
                path: tmp.path().to_path_buf(),
                tree: bg_tree,
                panes: vec![
                    // Pane 20: Standby Pi pane with `session_id: None` -> bare `pi` on wake.
                    SavedPane {
                        authority: None,
                        id: 20,
                        kind: SavedPaneKind::Terminal,
                        cwd: tmp.path().to_path_buf(),
                        name: Some("standby-pi-none".to_string()),
                        plugin_id: None,
                        plugin_state: None,
                        heartbeat: None,
                        runtime_kind: None,
                        launch: None,
                        slots: HashMap::new(),
                        agent_session: Some(SavedAgentSession {
                            fleet_result: None,
                            fleet_seen: false,
                            fleet_dismissed: false,
                            fleet_done_unseen: false,
                            fleet_since: 0,
                            last_interaction_at: 0,
                            harness: "pi".to_string(),
                            config_name: None,
                            claude_memory: None,
                            definition_source: None,
                            permission_posture: None,
                            session_id: None,
                            last_state: AgentState::Idle,
                            last_blocked_reason: None,
                            last_detail: None,
                            parent_pane_id: None,
                            spawned_by: None,
                            pending_child_results: Vec::new(),
                            ephemeral: false,
                            tail_preview: None,
                            turn_since_completed: false,
                            standby_scrollback_tail: None,
                        }),
                    },
                    // Pane 21: Standby Pi pane with missing `session_id` -> bare `pi` on wake.
                    SavedPane {
                        authority: None,
                        id: 21,
                        kind: SavedPaneKind::Terminal,
                        cwd: tmp.path().to_path_buf(),
                        name: Some("standby-pi-missing".to_string()),
                        plugin_id: None,
                        plugin_state: None,
                        heartbeat: None,
                        runtime_kind: None,
                        launch: None,
                        slots: HashMap::new(),
                        agent_session: Some(SavedAgentSession {
                            fleet_result: None,
                            fleet_seen: false,
                            fleet_dismissed: false,
                            fleet_done_unseen: false,
                            fleet_since: 0,
                            last_interaction_at: 0,
                            harness: "pi".to_string(),
                            config_name: None,
                            claude_memory: None,
                            definition_source: None,
                            permission_posture: None,
                            session_id: Some("pi-unpersisted-21".to_string()),
                            last_state: AgentState::Idle,
                            last_blocked_reason: None,
                            last_detail: None,
                            parent_pane_id: None,
                            spawned_by: None,
                            pending_child_results: Vec::new(),
                            ephemeral: false,
                            tail_preview: None,
                            turn_since_completed: false,
                            standby_scrollback_tail: None,
                        }),
                    },
                ],
                focused_pane: Some(t20),
                grid_x: 0,
                grid_y: 0,
                window_id: 2,
                context_id: 2,
            },
        ],
        context_active_window: HashMap::from([(1, 1), (2, 2)]),
    }
    .with_strips_from_windows();

    ws.save_to(profile_dir.path()).expect("save workspace");
    let mut h = HostHarness::from_profile_dir(profile_dir.path());

    let term10 = h.app.windows[0].panes[&10].as_terminal().expect("pane 10");
    assert_eq!(term10.last_resumed_command.as_deref(), Some("pi"));
    assert_eq!(term10.agent_session_id, None);

    let term11 = h.app.windows[0].panes[&11].as_terminal().expect("pane 11");
    assert_eq!(
        term11.last_resumed_command.as_deref(),
        Some("pi"),
        "missing Pi session file must fall back to bare `pi` launch"
    );
    assert_eq!(
        term11.agent_session_id, None,
        "unpersisted Pi session_id must be cleared when falling back to bare `pi`"
    );

    let term12 = h.app.windows[0].panes[&12].as_terminal().expect("pane 12");
    assert_eq!(
        term12.last_resumed_command.as_deref(),
        Some("pi --session pi-persisted-12"),
        "persisted Pi session file must resume with `pi --session <id>`"
    );
    assert_eq!(term12.agent_session_id.as_deref(), Some("pi-persisted-12"));

    // Starting and immediately exiting a blank `pi` instance (reporting `idle` with `session_id: None`)
    // on pane 12 must NOT clobber its previously persisted `agent_session_id`.
    h.inject_ipc(HostRequest::SetAgentState {
        pane_id: 12,
        state: AgentState::Idle,
        agent: "pi".to_string(),
        detail: None,
        session_id: None,
        event: Some("session_start".to_string()),
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();
    h.inject_ipc(HostRequest::SetAgentState {
        pane_id: 12,
        state: AgentState::Idle,
        agent: "pi".to_string(),
        detail: None,
        session_id: None,
        event: Some("session_shutdown".to_string()),
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();

    let term12_after = h.app.windows[0].panes[&12].as_terminal().expect("pane 12");
    assert_eq!(
        term12_after.agent_session_id.as_deref(),
        Some("pi-persisted-12"),
        "blank Pi startup/shutdown must not clobber a previously persisted session_id"
    );
    assert_eq!(
        term12_after
            .build_saved_agent_session()
            .and_then(|s| s.session_id)
            .as_deref(),
        Some("pi-persisted-12")
    );

    // Waking standby panes 20 (`session_id: None`) and 21 (missing `session_id`) dispatches bare `pi`.
    for pane_id in [20, 21] {
        let (win_idx, _) = h
            .app
            .find_pane_in_any_window(pane_id)
            .expect("standby pane exists");
        assert_eq!(
            h.app.windows[win_idx].panes[&pane_id]
                .as_terminal()
                .expect("terminal pane")
                .standby_resume_command
                .as_ref()
                .map(|command| command.run.as_str()),
            Some("pi"),
            "Standby display must use the restore-time availability cache"
        );
    }
    for pane_id in [20, 21] {
        let send_resp = crate::testing::reply::expect(&format!("wake-{pane_id}"));
        h.inject_ipc(HostRequest::SendToPane {
            generated_operation_id: false,
            pane_id,
            text: "\n".to_string(),
            submit: false,
            paste: false,
            response_file: Some(send_resp),
            operation_id: None,
        });
        h.hidden_frame();

        let (win_idx, _) = h
            .app
            .find_pane_in_any_window(pane_id)
            .expect("standby pane exists");
        let term = h.app.windows[win_idx].panes[&pane_id]
            .as_terminal()
            .expect("terminal pane");
        assert!(!term.is_standby());
        assert_eq!(
            term.last_resumed_command.as_deref(),
            Some("pi"),
            "standby pane {pane_id} must wake with bare `pi` launch"
        );
        assert_eq!(term.agent_session_id, None);
    }
}
