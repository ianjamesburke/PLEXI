//! Team orchestration over agent runs, worker panes, and validated results.
#[cfg(test)]
mod tests {
    use crate::testing::HostHarness;
    use serde_json::{json, Value};

    /// The fixtures' teams act for a caller holding the members' tools.
    fn team_caller() -> crate::agent::runs::AgentsCaller {
        let row = |tool: &str| crate::agent::runs::CeilingRow {
            tool: tool.to_string(),
            decision: crate::broker::Decision::Allow,
            duration: crate::broker::GrantDuration::Always,
            expires_at: None,
            bound_run: None,
        };
        crate::agent::runs::AgentsCaller::Host {
            ceiling: vec![row("agents.review"), row("agents.ping"), row("agents.admin")],
        }
    }

    /// A pane holding nothing in the grant store.
    fn bare_pane_caller(pane: u64) -> crate::agent::runs::AgentsCaller {
        crate::agent::runs::AgentsCaller::Principal {
            principal: crate::broker::principal::Principal::Pane(
                crate::broker::principal::PanePrincipal::for_test(pane),
            ),
            acting_for: None,
            agent: None,
            context_root: None,
            context_denied: false,
        }
    }

    fn scripted_fixture() -> (HostHarness, std::path::PathBuf) {
        let mut h = HostHarness::new();
        crate::broker::host_policy::enable_for_test(
            h.profile_dir(),
            &[crate::release::ReleaseFeature::AgentMesh],
        );
        // An installed profile always has a config file (seeded on install).
        std::fs::write(h.profile_dir().join("config.toml"), "").unwrap();
        h.add_test_pane();
        let workspace = h.workspace_root();
        let dir = workspace
            .join(crate::config::workspace_channel_dir())
            .join("teams");
        std::fs::create_dir_all(&dir).unwrap();
        let mut team = crate::agent::team::builtin();
        for member in &mut team.members {
            member.harness = "script".into();
            member.command = Some("true".into());
        }
        std::fs::write(dir.join("test-team.toml"), toml::to_string(&team).unwrap()).unwrap();
        (h, workspace)
    }
    /// Stint 2126: `agent_children` changes only `agent spawn` placement; a
    /// team run keeps its portal-backed sub-context and members.
    #[test]
    fn team_run_with_agent_children_on_is_placed_as_today() {
        use crate::release::ReleaseFeature;
        let _x = crate::release::set_test_experiments(&[
            ReleaseFeature::AgentMesh,
            ReleaseFeature::AgentChildren,
        ]);
        let (mut h, workspace) = scripted_fixture();
        let reply = crate::testing::reply::expect("children");
        h.app.start_team(&json!({"workspace":workspace,"name":"test-team","question":"Choose","out":workspace.join("out")}), &team_caller(), reply.as_str()).unwrap();
        let root = h.app.team_runs[0].root_pane;
        let team_ctx = h.app.windows[h.app.find_pane_in_any_window(root).unwrap().0].context_id;
        assert!(h.app.conjoined_contexts.is_empty());
        assert!(h.app.windows.iter().flat_map(|w| w.panes.values()).any(|p| p.portal_target() == Some(team_ctx)));
        for (member, _) in &h.app.team_runs[0].members {
            let win = h.app.find_pane_in_any_window(*member).unwrap().0;
            assert_eq!(h.app.windows[win].context_id, team_ctx);
        }
    }

    #[test]
    fn team_timeout_keeps_members_and_revokes_runs_with_failed_report() {
        let (mut h, workspace) = scripted_fixture();
        let reply = crate::testing::reply::expect("timeout");
        h.app.start_team(&json!({"workspace":workspace,"name":"test-team","question":"Choose","out":workspace.join("out")}), &team_caller(), reply.as_str()).unwrap();
        let run_ids = h.app.team_runs[0].run_ids.clone();
        let state_dir = h.profile_dir().to_path_buf();
        let panes: Vec<_> = h.app.team_runs[0].members.iter().map(|(p, _)| *p).collect();
        // Exercise the same broker entry point used by a run-scoped MCP bearer.
        let denied = crate::agent::runs::handle_request(
            "call",
            &json!({"workspace":state_dir.clone(),"run_id":run_ids[1],"tool":"agents.review","input_json":"{}"}), &crate::agent::runs::AgentsCaller::Host { ceiling: Vec::new() });
        assert_eq!(denied["error_code"], "permission_denied", "{denied}");
        h.app.team_runs[0].deadline = std::time::Instant::now();
        h.hidden_frame();
        let response: Value =
            serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap();
        assert_eq!(response["ok"], false);
        assert!(workspace.join("out/RESULT.md").exists());
        assert!(h.app.team_runs.is_empty());
        for pane in panes {
            assert!(h.app.find_pane_in_any_window(pane).is_some());
        }
        for id in run_ids {
            let run = crate::agent::runs::handle_request(
                "show_run",
                &json!({"workspace":state_dir,"id":id}), &crate::agent::runs::AgentsCaller::Host { ceiling: Vec::new() });
            assert_eq!(run["run"]["active"], false);
        }
    }
    #[test]
    fn team_failed_members_keep_ballot_and_evidence_below_quorum() {
        check_failed_team(None, 1, "FAILED");
    }
    #[test]
    fn team_quorum_publishes_partial_winner_and_excluded_member() {
        check_failed_team(Some(2), 2, "PARTIAL");
    }
    #[test]
    fn clean_unreported_member_degrades_quorum_and_keeps_its_output_as_diagnostics() {
        let (mut h, workspace) = scripted_fixture();
        let reply = crate::testing::reply::expect("reply");
        h.app.start_team(&json!({"workspace":workspace,"name":"test-team","question":"Choose","out":workspace.join("out")}), &team_caller(), reply.as_str()).unwrap();
        let panes: Vec<_> = h.app.team_runs[0].members.iter().map(|(p, _)| *p).collect();
        for (i, pane) in panes.iter().take(2).enumerate() {
            h.inject_ipc(serde_json::from_value(json!({"type":"agent_done","pane_id":pane,
                "result":json!({"ranking":["Proceed","Experiment","Defer"],"rationale":format!("Valid ballot {i}")}).to_string(),
                "response_file":crate::testing::reply::expect(&format!("done-{i}"))})).unwrap());
        }
        h.hidden_frame();
        h.inject_ipc(serde_json::from_value(json!({"type":"set_agent_state","pane_id":panes[2],"state":"exited_unreported","agent":"script",
            "event":"HarnessExit","detail":"harness exited with code 0 without agent done"})).unwrap());
        h.hidden_frame();
        let worker = h.app.windows.iter().find_map(|window| window.panes.get(&panes[2])).unwrap();
        assert_eq!(worker.agent().unwrap().state, plexi_protocol::AgentState::ExitedUnreported);
        let response: Value =
            serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap();
        assert_eq!(response["status"], "PARTIAL");
        assert!(h.app.pane_results[&panes[2]].committed.is_none());
        assert_eq!(
            h.app.pane_results[&panes[2]].unvalidated.as_ref().unwrap()["unvalidated"],
            true
        );
        let report = std::fs::read_to_string(workspace.join("out/RESULT.md")).unwrap();
        assert!(report.contains("Quorum degraded: 2 of 3 valid ballots"));
        assert!(report.contains("exited without report (not a valid ballot)"));
    }
    #[test]
    fn clean_unreported_schema_fallback_is_not_presented_as_valid() {
        let (mut h, workspace) = scripted_fixture();
        let reply = crate::testing::reply::expect("reply");
        h.app.start_team(&json!({"workspace":workspace,"name":"test-team","question":"Choose","out":workspace.join("out")}), &team_caller(), reply.as_str()).unwrap();
        let pane = h.app.team_runs[0].members[0].0;
        h.app
            .pane_results
            .entry(pane)
            .or_default()
            .set_schema(json!({"type":"object","required":["ranking"]}), None)
            .unwrap();
        h.inject_ipc(serde_json::from_value(json!({"type":"set_agent_state","pane_id":pane,"state":"exited_unreported","agent":"script",
            "event":"HarnessExit","detail":"harness exited with code 0 without agent done"})).unwrap());
        h.hidden_frame();
        assert!(h.app.pane_results[&pane].committed.is_none());
        let fallback = h.app.pane_results[&pane].unvalidated.as_ref().unwrap();
        assert_eq!(fallback["source"], "final_output");
        assert_eq!(fallback["unvalidated"], true);
        assert!(fallback["schema_error"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
    }
    fn check_failed_team(quorum: Option<usize>, valid: usize, status: &str) {
        let (mut h, workspace) = scripted_fixture();
        if let Some(quorum) = quorum {
            let path = workspace
                .join(crate::config::workspace_channel_dir())
                .join("teams/test-team.toml");
            let raw = std::fs::read_to_string(&path).unwrap();
            std::fs::write(path, format!("quorum = {quorum}\n{raw}")).unwrap();
        }
        let reply = crate::testing::reply::expect("reply");
        h.app.start_team(&json!({"workspace":workspace,"name":"test-team","question":"Choose","out":workspace.join("out")}), &team_caller(), reply.as_str()).unwrap();
        let root = h.app.team_runs[0].root_pane;
        let panes: Vec<_> = h.app.team_runs[0].members.iter().map(|(p, _)| *p).collect();
        let waits: Vec<String> = (0..panes.len())
            .map(|i| crate::testing::reply::expect(&format!("wait-{i}")))
            .collect();
        for (i, pane) in panes.iter().enumerate() {
            if i >= valid {
                h.app.park_agent_tool_wait(*pane, &waits[i]);
            }
            let request = if i < valid {
                json!({"type":"agent_done", "pane_id":pane,
                    "result":json!({"ranking":["Proceed","Experiment","Defer"],"rationale":format!("Valid ballot {i}")}).to_string(),
                    "response_file":crate::testing::reply::expect(&format!("done-{i}"))})
            } else {
                json!({"type":"set_agent_state","pane_id":pane,"state":"failed","agent":"script",
                    "event":"HarnessExit","detail":format!("harness exited with code {i} without agent done")})
            };
            h.inject_ipc(serde_json::from_value(request).unwrap());
        }
        h.hidden_frame();
        assert!(
            h.app.team_runs.is_empty(),
            "terminal failures must not wait for the deadline"
        );
        let response: Value =
            serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap();
        assert_eq!(response["status"], status);
        let fleet = h.app.agents_view(plexi_protocol::FleetFilter::All);
        for (i, pane) in panes.iter().enumerate().skip(valid) {
            let terminal = h
                .app
                .windows
                .iter()
                .find_map(|w| w.panes.get(pane))
                .unwrap();
            assert_eq!(
                terminal.agent().unwrap().state,
                plexi_protocol::AgentState::Failed
            );
            let row = fleet
                .tasks
                .iter()
                .flat_map(|task| &task.rows)
                .find(|row| row.pane_id == *pane)
                .unwrap();
            assert_eq!(row.display_state, crate::agent::fleet::DisplayState::Failed);
            assert!(row.tail.as_ref().unwrap().contains("harness exited"));
            let wait = crate::testing::reply::json(&waits[i]);
            assert_eq!(wait["status"], "failed");
        }
        let report = std::fs::read_to_string(workspace.join("out/RESULT.md")).unwrap();
        assert!(report.contains(status));
        assert!(report.contains("Valid ballot 0"));
        assert!(report.contains("failed: harness exited with code 2"));
        assert_eq!(report.contains("## Borda ranking"), quorum.is_some());
        if quorum.is_some() {
            assert!(report.contains("Excluded: strategist"));
        }
        for pane in panes.into_iter().chain([root]) {
            assert!(h.app.find_pane_in_any_window(pane).is_some());
        }
    }
    #[test]
    fn accepted_ballot_survives_late_harness_exit() {
        let (mut h, workspace) = scripted_fixture();
        let reply = crate::testing::reply::expect("reply");
        h.app.start_team(&json!({"workspace":workspace,"name":"test-team","question":"Choose","out":workspace.join("out")}), &team_caller(), reply.as_str()).unwrap();
        let pane = h.app.team_runs[0].members[0].0;
        h.inject_ipc(serde_json::from_value(json!({"type":"agent_done","pane_id":pane,
            "result":json!({"ranking":["Proceed","Experiment","Defer"],"rationale":"Accepted"}).to_string(),
            "response_file":crate::testing::reply::expect("done")})).unwrap());
        h.hidden_frame();
        h.inject_ipc(serde_json::from_value(json!({"type":"set_agent_state","pane_id":pane,"state":"failed","agent":"script","event":"HarnessExit","detail":"harness exited with code 0 without agent done"})).unwrap());
        h.hidden_frame();
        assert!(h.app.pane_results[&pane].committed.is_some());
        let terminal = h
            .app
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane))
            .unwrap()
            .as_terminal()
            .unwrap();
        assert!(terminal.agent_completed);
        assert_ne!(
            terminal.agent.as_ref().unwrap().state,
            plexi_protocol::AgentState::Failed
        );
        h.app.team_runs[0].deadline = std::time::Instant::now();
        h.hidden_frame();
    }
    #[test]
    fn team_preserves_existing_result_and_refuses_caller_grant_widening() {
        let (mut h, workspace) = scripted_fixture();
        std::fs::write(workspace.join("RESULT.md"), "keep me").unwrap();
        let reply = crate::testing::reply::expect("reply");
        let request =
            json!({"workspace":workspace,"name":"test-team","question":"Choose","out":workspace});
        assert!(h
            .app
            .start_team(&request, &team_caller(), reply.as_str())
            .unwrap_err()
            .contains("already exists"));
        assert_eq!(
            std::fs::read_to_string(workspace.join("RESULT.md")).unwrap(),
            "keep me"
        );
        let mut team = crate::agent::team::builtin();
        team.members[0].grants = vec!["agents.review=allow".into()];
        let path = workspace
            .join(crate::config::workspace_channel_dir())
            .join("teams/test-team.toml");
        std::fs::write(path, toml::to_string(&team).unwrap()).unwrap();
        let caller = h.add_test_pane();
        let request = json!({"workspace":workspace,"name":"test-team","question":"Choose","out":workspace.join("other")});
        assert!(h
            .app
            .start_team(&request, &bare_pane_caller(caller), reply.as_str())
            .is_err());
        assert!(h.app.team_runs.is_empty());
    }

    #[test]
    fn global_team_run_defaults_output_under_profile_sessions() {
        let mut h = HostHarness::new();
        crate::broker::host_policy::enable_for_test(
            h.profile_dir(),
            &[crate::release::ReleaseFeature::AgentMesh],
        );
        h.add_test_pane();
        let profile = h.profile_dir().to_path_buf();
        let global_teams = profile.join("teams");
        std::fs::create_dir_all(&global_teams).unwrap();
        let mut team = crate::agent::team::builtin();
        for member in &mut team.members {
            member.harness = "script".into();
            member.command = Some("true".into());
        }
        std::fs::write(
            global_teams.join("global-team.toml"),
            toml::to_string(&team).unwrap(),
        )
        .unwrap();
        let reply = crate::testing::reply::expect("reply");
        h.app
            .start_team(
                &json!({
                    "workspace": profile.clone(), "name": "global-team", "question": "Choose",
                    "global_scope": true, "timeout": 60
                }),
                &team_caller(),
                reply.as_str())
            .unwrap();
        let out = &h.app.team_runs[0].out;
        // The run canonicalizes its state dir (/var -> /private/var on macOS).
        let profile = crate::platform::path::canonical_or_self(&profile);
        assert!(out.starts_with(profile.join("sessions/teams")), "{out:?}");
    }

    #[test]
    fn team_run_keeps_execution_cwd_separate_from_channel_state() {
        let mut h = HostHarness::new();
        crate::broker::host_policy::enable_for_test(
            h.profile_dir(),
            &[crate::release::ReleaseFeature::AgentMesh],
        );
        std::fs::write(
            h.profile_dir().join("config.toml"),
            // The built-in team's Pi member runs on [agents.default].
            crate::config::agent_snippet(crate::config::DEFAULT_AGENT_ENTRY),
        )
        .unwrap();
        h.add_test_pane();
        let workspace = h.workspace_root();
        let reply = crate::testing::reply::expect("reply");

        h.app
            .start_team(
                &json!({
                    "workspace": workspace, "name": "consult-experts", "question": "Choose",
                    "global_scope": true,
                }),
                &team_caller(),
                reply.as_str())
            .unwrap();

        assert_eq!(h.app.team_runs.len(), 1);
    }

    #[test]
    fn human_pane_can_run_global_team_from_live_cwd() {
        let mut h = HostHarness::new();
        crate::broker::host_policy::enable_for_test(
            h.profile_dir(),
            &[crate::release::ReleaseFeature::AgentMesh],
        );
        std::fs::write(
            h.profile_dir().join("config.toml"),
            // The built-in team's Pi member runs on [agents.default].
            crate::config::agent_snippet(crate::config::DEFAULT_AGENT_ENTRY),
        )
        .unwrap();
        h.add_focused_terminal();
        let profile = h.profile_dir().to_path_buf();
        let teams = profile.join("teams");
        std::fs::create_dir_all(&teams).unwrap();
        std::fs::write(
            teams.join("global-team.toml"),
            toml::to_string(&crate::agent::team::builtin()).unwrap(),
        )
        .unwrap();
        let reply = crate::testing::reply::expect("reply");

        h.app
            .start_team(
                &json!({
                    "workspace": profile, "name": "global-team", "question": "Choose",
                    "global_scope": true,
                }),
                &team_caller(),
                reply.as_str())
            .unwrap();

        assert_eq!(h.app.team_runs.len(), 1);
    }

    #[test]
    fn agent_cannot_gain_team_authority_by_changing_directory() {
        let mut h = HostHarness::new();
        crate::broker::host_policy::enable_for_test(
            h.profile_dir(),
            &[crate::release::ReleaseFeature::AgentMesh],
        );
        let caller = h.add_focused_terminal();
        h.app.windows[0]
            .panes
            .get_mut(&caller)
            .unwrap()
            .set_agent(Some(plexi_protocol::PaneAgentState {
                agent: "codex".into(),
                state: plexi_protocol::AgentState::Working,
                pane_id: caller,
                detail: None,
                session_id: None,
            }));
        let profile = h.profile_dir().to_path_buf();
        let teams = profile.join("teams");
        std::fs::create_dir_all(&teams).unwrap();
        std::fs::write(
            teams.join("global-team.toml"),
            toml::to_string(&crate::agent::team::builtin()).unwrap(),
        )
        .unwrap();
        let outside = tempfile::tempdir().unwrap();
        let payload = json!({
            "execution_cwd": outside.path(), "state_dir": profile,
            "name": "global-team", "question": "Choose",
        });
        let admitted = h.app.agents_caller(&h.origin_from_pane(caller), &payload).unwrap();
        let error = h
            .app
            .start_team(
                &payload,
                &admitted,
                h.workspace_root().join("reply.json").to_str().unwrap())
            .unwrap_err();

        assert!(error.contains("outside the caller's context"), "{error}");
        assert!(h.app.team_runs.is_empty());
    }

    /// Stint 2152: a Pi member with no model and no config entry fails the
    /// run naming the entry, never launching on the person's own Pi default.
    #[test]
    fn pi_member_without_agents_entry_fails_the_team_naming_the_entry() {
        let (mut h, workspace) = scripted_fixture();
        let path = workspace
            .join(crate::config::workspace_channel_dir())
            .join("teams/test-team.toml");
        let mut team: crate::agent::team::Team =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        team.members[0].harness = "pi".into();
        team.members[0].command = None;
        std::fs::write(&path, toml::to_string(&team).unwrap()).unwrap();
        let reply = crate::testing::reply::expect("pi-entry");
        h.app.start_team(&json!({"workspace":workspace,"name":"test-team","question":"Choose","out":workspace.join("out")}), &team_caller(), reply.as_str()).unwrap();
        let response = crate::testing::reply::read_to_string(&reply).unwrap();
        assert!(h.app.team_runs.is_empty(), "{response}");
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["ok"], false, "{response}");
        let text = response.to_string();
        assert!(
            text.contains("team member 'pragmatist' runs Pi with no model")
                && text.contains("no [agents.default] entry in "),
            "{response}"
        );
    }

    #[test]
    fn legacy_team_request_uses_its_workspace_definition() {
        let (mut h, workspace) = scripted_fixture();
        let reply = crate::testing::reply::expect("reply");

        h.app
            .start_team(
                &json!({
                    "workspace": workspace, "name": "test-team", "question": "Choose",
                    "out": workspace.join("out"),
                }),
                &team_caller(),
                reply.as_str())
            .unwrap();

        assert_eq!(h.app.team_runs.len(), 1);
    }

    #[test]
    fn team_run_collects_three_agent_done_results_while_hidden_and_records_trace() {
        let mut h = HostHarness::new();
        crate::broker::host_policy::enable_for_test(
            h.profile_dir(),
            &[crate::release::ReleaseFeature::AgentMesh],
        );
        let shell = h.add_focused_terminal();
        let workspace = h.workspace_root();
        let dir = workspace
            .join(crate::config::workspace_channel_dir())
            .join("teams");
        std::fs::create_dir_all(&dir).unwrap();
        let mut team = crate::agent::team::builtin();
        for member in &mut team.members {
            member.harness = "script".into();
            member.command = Some("true".into());
        }
        std::fs::write(dir.join("test-team.toml"), toml::to_string(&team).unwrap()).unwrap();
        let out = workspace.join("result");
        let reply = crate::testing::reply::expect("team-reply");
        h.inject_from_pane(
            shell,
            serde_json::from_value(json!({
                "type":"agents_api", "op":"team_run", "payload": {
                    "workspace": workspace, "name":"test-team", "question":"Which action?",
                    "out":out, "timeout":60
                }, "response_file":reply
            }))
            .unwrap(),
        );
        h.hidden_frame();
        assert!(
            !crate::testing::reply::answered(&reply),
            "team run must park until all members finish"
        );
        let fleet = h.app.agents_view(plexi_protocol::FleetFilter::All);
        let task = fleet
            .tasks
            .iter()
            .find(|t| t.rows.len() == 3)
            .expect("three members under one task");
        let members: Vec<_> = task.rows.iter().map(|r| r.pane_id).collect();
        let invalid_reply = crate::testing::reply::expect("invalid");
        h.inject_ipc(serde_json::from_value(json!({"type":"agent_done","pane_id":members[0],
            "result":json!({"ranking":["Proceed","Proceed","Defer"],"rationale":"duplicate"}).to_string(),
            "response_file":invalid_reply})).unwrap());
        h.hidden_frame();
        let invalid: Value =
            serde_json::from_str(&crate::testing::reply::read_to_string(&invalid_reply).unwrap()).unwrap();
        assert_eq!(invalid["ok"], false);
        assert!(!crate::testing::reply::answered(&reply));
        for (i, pane) in members.iter().enumerate() {
            let mut ranking = team.options.clone();
            ranking.rotate_left(i);
            h.inject_ipc(serde_json::from_value(json!({
                "type":"agent_done", "pane_id":pane,
                "result":json!({"ranking":ranking,"rationale":format!("Reason {i}")}).to_string(),
                "response_file":crate::testing::reply::expect(&format!("done-{i}"))
            })).unwrap());
            h.hidden_frame();
            if i < 2 {
                assert!(!crate::testing::reply::answered(&reply));
            }
        }
        h.hidden_frame();
        let response: Value =
            serde_json::from_str(&crate::testing::reply::read_to_string(&reply).unwrap()).unwrap();
        assert_eq!(response["ok"], true, "{response}");
        let result = std::fs::read_to_string(out.join("RESULT.md")).unwrap();
        for i in 0..3 {
            assert!(result.contains(&format!("Reason {i}")));
        }
        assert!(result.contains("Borda"));
        let (_, _, trace) =
            crate::cli::debug::build_show(&crate::config::config_dir(), Some("latest"), None, None)
                .unwrap();
        assert!(trace.iter().any(|e| e["kind"] == "team_start"));
        assert_eq!(
            trace
                .iter()
                .filter(|e| e["kind"] == "team_member_spawn")
                .count(),
            3
        );
        for pane in members {
            h.app.close_pane_by_id(pane);
        }
    }
}
use super::PlexiApp;
use crate::agent::team::{Ballot, MemberOutcome, Team};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) struct TeamRun {
    team_name: String,
    team: Team,
    question: String,
    /// Live folder where every coordinator/member command executes.
    execution_cwd: PathBuf,
    /// Channel-owned storage for head/run state. This is never inferred from
    /// the execution directory or a folder definition.
    state_dir: PathBuf,
    out: PathBuf,
    response_file: String,
    root_pane: u64,
    context_id: u64,
    pub(crate) run_ids: Vec<String>,
    pub(crate) members: Vec<(u64, String)>,
    deadline: Instant,
    /// The team's agents-API caller: its own run principal, bounded by
    /// what the starting caller held (stint 1285).
    host: crate::agent::runs::AgentsCaller,
}
fn api(
    workspace: &Path,
    op: &str,
    mut payload: Value,
    caller: &crate::agent::runs::AgentsCaller,
) -> Result<Value, String> {
    payload["workspace"] = json!(workspace);
    let result = crate::agent::runs::handle_request(op, &payload, caller);
    if result["ok"] == true {
        Ok(result)
    } else {
        Err(result["error"]
            .as_str()
            .unwrap_or("agents API failed")
            .to_string())
    }
}
fn field(value: &Value, key: &str) -> Result<String, String> {
    value[key]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("missing {key}"))
}
impl PlexiApp {
    pub(crate) fn team_member_for_pane(&self, pane: u64) -> Option<String> {
        self.team_runs
            .iter()
            .flat_map(|run| &run.members)
            .find(|(id, _)| *id == pane)
            .map(|(_, member)| member.clone())
    }
    /// Start a team for `caller` (stint 1285): the caller is the host's
    /// classification of the request, never a pane named in the payload.
    pub(crate) fn start_team(
        &mut self,
        payload: &Value,
        caller: &crate::agent::runs::AgentsCaller,
        response_file: &str,
    ) -> Result<(), String> {
        super::agent_open::admit_agent_mesh_route("team_run")?;
        // Keep execution, optional definition lookup, and persistent state as
        // distinct bindings. In particular, a config directory must not become
        // the authority or cwd merely because it supplied a team definition.
        let execution_cwd = PathBuf::from(
            field(payload, "execution_cwd").or_else(|_| field(payload, "workspace"))?,
        )
        .canonicalize()
        .map_err(|e| format!("team execution directory: {e}"))?;
        let state_dir = PathBuf::from(
            field(payload, "state_dir")
                .unwrap_or_else(|_| crate::config::config_dir().display().to_string()),
        )
        .canonicalize()
        .map_err(|e| format!("team state directory: {e}"))?;
        let profile = crate::platform::path::canonical_or_self(&crate::config::config_dir());
        if state_dir != profile {
            return Err(format!(
                "team state directory must be the channel data directory ({})",
                profile.display()
            ));
        }
        let name = field(payload, "name")?;
        let question = field(payload, "question")?;
        if question.trim().is_empty() {
            return Err("question cannot be empty".into());
        }
        let config_root = payload["config_root"]
            .as_str()
            .map(PathBuf::from)
            .map(|path| crate::platform::path::canonical_or_self(&path))
            // Compatibility for in-host callers predating the separate
            // bindings. The CLI always sends config_root explicitly.
            .or_else(|| {
                payload
                    .get("execution_cwd")
                    .is_none()
                    .then(|| execution_cwd.clone())
            });
        let mut team = crate::agent::team::load(config_root.as_deref(), &name)?;
        if let Some(options) = payload["options"].as_array().filter(|a| !a.is_empty()) {
            team.options = options
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| "options must be strings".to_string())
                })
                .collect::<Result<_, _>>()?;
        }
        team.validate()?;
        let timeout = payload["timeout"].as_u64().unwrap_or(600);
        if !(1..=86400).contains(&timeout) {
            return Err("timeout must be 1..86400 seconds".into());
        }
        if caller.context_denied() {
            return Err(format!(
                "permission_denied: {} is outside the caller's context",
                execution_cwd.display()
            ));
        }
        let caller_pane = caller.pane();
        if caller_pane.is_some_and(|id| self.find_pane_in_any_window(id).is_none()) {
            return Err("caller pane not found".into());
        }
        // The team acts under its own run principal, bounded by what the
        // caller holds where it runs. Storage in the state directory is not
        // an authority decision.
        let host = crate::agent::runs::AgentsCaller::Host {
            ceiling: caller.ceiling(&execution_cwd, None),
        };
        let id = format!("team-{}", uuid::Uuid::new_v4().simple());
        let out = payload["out"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("sessions").join("teams").join(&id));
        if !out.is_absolute() {
            return Err("output directory must be absolute".into());
        }
        if out.join("RESULT.md").exists() {
            return Err("RESULT.md already exists; choose a new output directory".into());
        }
        std::fs::create_dir_all(&out).map_err(|e| format!("create {}: {e}", out.display()))?;
        let mut grants: Vec<String> = team.members.iter().flat_map(|m| m.grants.clone()).collect();
        // One parent policy per tool, using the strongest requested decision.
        grants.sort();
        grants.dedup();
        let mut union = std::collections::BTreeMap::<String, String>::new();
        for spec in grants {
            let (tool, decision) = spec
                .split_once('=')
                .ok_or_else(|| format!("invalid grant {spec}"))?;
            // One ordering of decisions; an unknown one is an error, never
            // ranked above allow (stint 1285).
            let rank = |d: &str| match d {
                "deny" => Ok(0),
                "ask" => Ok(1),
                "allow" | "allow:hard" | "allow:soft" => Ok(2),
                other => Err(format!("invalid grant decision {other} in {spec}")),
            };
            let new_rank = rank(decision)?;
            if union
                .get(tool)
                .map_or(Ok(true), |old| rank(old).map(|old| new_rank > old))?
            {
                union.insert(tool.into(), decision.into());
            }
        }
        let parent_grants: Vec<_> = union.iter().map(|(t, d)| format!("{t}={d}")).collect();
        api(
            &state_dir,
            "create_agent",
            json!({
                "name": id,
                "temporary": true,
                "grants": parent_grants,
            }),
            &host,
        )?;
        let parent = api(
            &state_dir,
            "spawn_run",
            json!({"agent":id,"admission":id}),
            &host,
        )?;
        let parent_run = field(&parent["run"], "id")?;
        let spawned = self.spawn_agent_worker_pane(
            &name,
            "team",
            ":",
            &question,
            Some(&id),
            false,
            caller_pane,
            Some(execution_cwd.clone()),
            None,
            None,
            false,
            None,
        );
        let (root_pane, context_id) = match spawned {
            Ok(ids) => ids,
            Err(error) => {
                if let Err(cleanup) = api(&state_dir, "finish_run", json!({"id":parent_run}), &host) {
                    log::error!("team setup cleanup: {cleanup}");
                }
                return Err(error);
            }
        };
        // The coordinator is a new task root, even when an agent launched it.
        for win in &mut self.windows {
            if let Some(t) = win
                .panes
                .get_mut(&root_pane)
                .and_then(|p| p.as_terminal_mut())
            {
                t.parent_pane_id = None;
            }
        }
        let mut run = TeamRun {
            team_name: name.clone(),
            team,
            question,
            execution_cwd,
            state_dir,
            out,
            response_file: response_file.into(),
            root_pane,
            context_id,
            run_ids: vec![parent_run],
            members: vec![],
            deadline: Instant::now() + Duration::from_secs(timeout),
            host,
        };
        crate::host::flight_recorder::record(
            "team_start",
            Some(context_id),
            Some(root_pane),
            None,
            json!({"team":name,"question":run.question,"run_id":run.run_ids[0]}),
        );
        log::info!(
            "agent_team: start team={name} root_pane={root_pane} members={}",
            run.team.members.len()
        );
        if let Err(error) = self.spawn_team_members(&mut run) {
            // finish_team has already replied and retired the partial task.
            self.finish_team(&run, Some(&error));
            return Ok(());
        }
        self.team_runs.push(run);
        self.ctx.request_repaint();
        Ok(())
    }
    fn spawn_team_members(&mut self, run: &mut TeamRun) -> Result<(), String> {
        let cli = std::env::current_exe().map_err(|e| format!("team executable: {e}"))?;
        let quote = crate::host::shell::shell_quote;
        let completion = format!(
            "{} --socket {} agent done",
            quote(&cli.to_string_lossy()),
            quote(&crate::platform::ipc::endpoint())
        );
        for (i, member) in run.team.members.iter().enumerate() {
            let member_agent = format!("{}-{i}", run.run_ids[0].replace('_', "-"));
            let child = api(
                &run.state_dir,
                "delegate",
                json!({"parent_run":run.run_ids[0],"name":member_agent,"grants":member.grants}),
                &run.host,
            )?;
            let child_run = field(&child["run"], "id")?;
            run.run_ids.push(child_run.clone());
            let task = format!("Role: {}. Independently answer this question: {}\nRank these options, best first, exactly once each: {}\nReturn JSON {{\"ranking\":[...],\"rationale\":\"your reasoning\"}} using `{completion} --result '<JSON>'`. Do not consult other members. Your Plexi broker run id is {}. Stored grants: {}. Use the host MCP endpoint with PLEXI_HOST_MCP_PORT and PLEXI_HOST_MCP_TOKEN for brokered tools. The stored policy grants no OS sandbox privileges.", member.role, run.question, serde_json::to_string(&run.team.options).map_err(|e| e.to_string())?, child_run, member.grants.join(", "));
            let mut definition_source = crate::agent::source::DefinitionSource::Raw;
            let body = if let Some(script) = &member.command {
                format!("plexi_team_result=$(/bin/sh -c {}) && {} --result \"$plexi_team_result\" --summary {}", quote(script), completion, quote(&member.role))
            } else {
                let harness = crate::cli::AgentHarness::parse(&member.harness)
                    .ok_or_else(|| "invalid member harness".to_string())?;
                let entries =
                    crate::cli::agent::launch_agent_entries(&member.role, &run.execution_cwd)?;
                let named = |error: String| format!("team member '{}' {error}", member.role);
                let member_cmd = if let Ok((mut def, _)) = crate::cli::agent::resolve_agent_definition_in(
                    &member.role,
                    &crate::config::config_dir(),
                    Some(&run.execution_cwd),
                ) {
                    if let Some(ref mut h_cfg) = def.harness {
                        if member.model.is_some() {
                            h_cfg.model = member.model.clone();
                        }
                    }
                    // A member casts one ballot for this run: a task, not one
                    // of the agent's chats, so it is given no memory folder.
                    let root = run.execution_cwd.canonicalize().ok();
                    definition_source = crate::agent::source::DefinitionSource::of(&def, root)?;
                    crate::cli::agent::build_agent_start_command(
                        &def,
                        harness.adapter(),
                        Some(&task),
                        None,
                        &entries,
                    )
                    .map_err(named)?
                } else {
                    definition_source = crate::agent::source::DefinitionSource::Unbound;
                    let flags = crate::cli::agent::pi_entry_args(
                        harness,
                        member.model.as_deref(),
                        None,
                        &entries,
                    )
                    .map_err(named)?;
                    harness.adapter().spawn_command_with_flags_and_extensions(
                        &task,
                        member.model.as_deref(),
                        None,
                        &flags,
                        &[],
                    )
                };
                crate::cli::agent::with_auto_state_hooks(harness.adapter(), member_cmd)
            };
            let command = format!(
                "export PLEXI_TEAM_RUN_ID={} PLEXI_TEAM_OPTIONS={}; {body}",
                quote(&child_run),
                quote(&serde_json::to_string(&run.team.options).map_err(|e| e.to_string())?)
            );
            let placement = self.resolve_agent_spawn_location(
                None,
                Some(run.root_pane),
                Some(run.execution_cwd.clone()),
                false,
                crate::pane_ops::create::AgentOrigin::Active,
            )?;
            // A member is admitted under the task pane's grant and its own
            // role, which must load if it is defined (stint 1632).
            let grant = crate::pane_ops::create::AgentWorkerGrant {
                source: match placement.parent_pane_id {
                    Some(parent) => self.caller_grant_source(parent),
                    None => crate::broker::pane_authority::GrantSource::Team,
                },
                role: self.admit_defined_worker_role(&member.role, &placement.effective_cwd)?,
                recorded: None,
            };
            let run_token = field(&child, "run_token")?;
            let (pane, _) = self.launch_agent_worker(
                crate::pane_ops::create::AgentWorkerLaunch {
                    grant,
                    pane_id: None,
                    spawned_by: Some(format!("team:{}/{}", run.team_name, run.run_ids[0])),
                    role: &member.role,
                    agent_role: Some(&member.role),
                    harness: &member.harness,
                    command: &command,
                    claude_memory: None,
                    definition_source: Some(definition_source),
                    task: &task,
                    ephemeral: false,
                    result_schema: Some(run.team.schema()),
                    run_token: Some(&run_token),
                },
                placement,
            )?;
            self.record_pane_provenance(pane);
            run.members.push((pane, member_agent));
            crate::host::flight_recorder::record(
                "team_member_spawn",
                Some(run.context_id),
                Some(pane),
                None,
                json!({"task_pane":run.root_pane,"role":member.role,"harness":member.harness,"run_id":child_run,"grants":member.grants}),
            );
            log::info!(
                "agent_team: member_spawn task={} pane={pane} role={}",
                run.root_pane,
                member.role
            );
        }
        Ok(())
    }
    fn team_member_outcomes(&self, run: &TeamRun) -> Vec<Option<MemberOutcome>> {
        run.team
            .members
            .iter()
            .enumerate()
            .map(|(i, _)| {
                let (pane, _) = run.members.get(i)?;
                let terminal = self
                    .windows
                    .iter()
                    .find_map(|w| w.panes.get(pane))
                    .and_then(|p| p.as_terminal());
                if terminal
                    .and_then(|terminal| terminal.agent.as_ref())
                    .is_some_and(|agent| {
                        agent.state == plexi_protocol::AgentState::ExitedUnreported
                    })
                {
                    let text = self
                        .pane_results
                        .get(pane)
                        .and_then(|r| r.unvalidated.as_ref())
                        .and_then(|value| {
                            value.get("unvalidated_text").or_else(|| value.get("text"))
                        })
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string();
                    return Some(MemberOutcome::ExitedWithoutReport(text));
                }
                if let Some(value) = self
                    .pane_results
                    .get(pane)
                    .and_then(|r| r.committed.clone())
                {
                    return Some(match serde_json::from_value::<Ballot>(value) {
                        Ok(ballot) => match ballot.validate(&run.team) {
                            Ok(()) => MemberOutcome::Ballot(ballot),
                            Err(error) => MemberOutcome::Failed(error),
                        },
                        Err(error) => MemberOutcome::Failed(format!("invalid ballot: {error}")),
                    });
                }
                let Some(terminal) = terminal else {
                    return Some(MemberOutcome::Failed(
                        "pane closed before completion".into(),
                    ));
                };
                if let Some(agent) = terminal
                    .agent
                    .as_ref()
                    .filter(|a| a.state == plexi_protocol::AgentState::Failed)
                {
                    return Some(MemberOutcome::Failed(
                        agent
                            .detail
                            .clone()
                            .unwrap_or_else(|| "harness failed".into()),
                    ));
                }
                if terminal.exited {
                    return Some(MemberOutcome::Failed(format!(
                        "harness exited {:?} without agent done",
                        terminal.exit_status
                    )));
                }
                None
            })
            .collect()
    }
    pub(crate) fn service_team_runs(&mut self, ctx: &egui::Context) {
        for run in std::mem::take(&mut self.team_runs) {
            let root_closed = self.find_pane_in_any_window(run.root_pane).is_none();
            if run.deadline <= Instant::now()
                || root_closed
                || self.team_member_outcomes(&run).iter().all(Option::is_some)
            {
                self.finish_team(
                    &run,
                    root_closed.then_some("team coordinator closed before completion"),
                );
            } else {
                self.team_runs.push(run);
            }
        }
        if let Some(deadline) = self.team_runs.iter().map(|r| r.deadline).min() {
            ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
        }
    }
    fn finish_team(&mut self, run: &TeamRun, failure: Option<&str>) {
        let outcomes: Vec<_> = self
            .team_member_outcomes(run)
            .into_iter()
            .map(|outcome| {
                outcome.unwrap_or_else(|| {
                    failure
                        .map(|reason| MemberOutcome::Failed(reason.into()))
                        .unwrap_or(MemberOutcome::TimedOut)
                })
            })
            .collect();
        // Keep every pane and valid ballot. A clean unreported exit remains a warning.
        for ((pane, _), outcome) in run.members.iter().zip(&outcomes) {
            if !matches!(
                outcome,
                MemberOutcome::Ballot(_) | MemberOutcome::ExitedWithoutReport(_)
            ) {
                self.mark_agent_failed(*pane, &outcome.summary());
            }
        }
        let report = crate::agent::team::report(&run.team, &run.question, &outcomes);
        let status = report.as_ref().map(|r| r.status).unwrap_or("FAILED");
        let report_text = report.as_ref().map(|r| r.text.clone()).unwrap_or_default();
        let mut outcome = report.and_then(|report| {
            use std::io::Write;
            let mut file = tempfile::NamedTempFile::new_in(&run.out)
                .map_err(|e| format!("create result: {e}"))?;
            file.write_all(report.text.as_bytes())
                .map_err(|e| format!("write result: {e}"))?;
            file.persist_noclobber(run.out.join("RESULT.md"))
                .map_err(|e| format!("publish result: {e}"))?;
            Ok(())
        });
        for id in run.run_ids.iter().rev() {
            if let Err(error) = api(&run.state_dir, "finish_run", json!({"id":id}), &run.host) {
                log::error!("agent_team: finish run {id}: {error}");
                outcome = Err(error);
            }
        }
        let summaries: Vec<_> = run
            .team
            .members
            .iter()
            .zip(&outcomes)
            .map(|(member, outcome)| format!("{}: {}", member.role, outcome.summary()))
            .collect();
        let ok = outcome.is_ok() && status != "FAILED";
        let error = outcome
            .err()
            .or_else(|| (!ok).then(|| "team failed: quorum not met".into()));
        if ok {
            for win in &mut self.windows {
                if let Some(t) = win
                    .panes
                    .get_mut(&run.root_pane)
                    .and_then(|p| p.as_terminal_mut())
                {
                    t.agent_completed = true;
                    if let Some(agent) = &mut t.agent {
                        agent.state = plexi_protocol::AgentState::Completed;
                        agent.detail = Some(format!("{status}: {}", summaries.join("; ")));
                    }
                }
            }
        } else {
            self.mark_agent_failed(
                run.root_pane,
                &format!(
                    "{}; {}",
                    error.as_deref().unwrap_or("team failed"),
                    summaries.join("; ")
                ),
            );
        }
        let ballots_json: Vec<Value> = run
            .team
            .members
            .iter()
            .zip(&outcomes)
            .filter_map(|(member, outcome)| match outcome {
                MemberOutcome::Ballot(b) => Some(json!({
                    "role": member.role,
                    "ranking": b.ranking,
                    "rationale": b.rationale,
                })),
                _ => None,
            })
            .collect();
        let reply = json!({"ok":ok,"status":if error.is_some() { "FAILED" } else { status },
            "error":error,"task_pane":run.root_pane,"members":run.members.iter().map(|(p,_)| p).collect::<Vec<_>>(),
            "member_summaries":summaries,"ballots":ballots_json,"report":report_text,"result_path":run.out.join("RESULT.md")});
        log::info!(
            "agent_team: finished task={} status={} error_chars={:?}",
            run.root_pane,
            reply["status"],
            error.map(|value| value.chars().count())
        );
        crate::host::flight_recorder::record(
            "team_finish",
            Some(run.context_id),
            Some(run.root_pane),
            None,
            reply.clone(),
        );
        self.refresh_portal_context_states();
        self.mark_workspace_dirty();
        crate::rpc::write_json_response(&run.response_file, reply);
    }

    pub(crate) fn mark_agent_failed(&mut self, pane_id: u64, reason: &str) {
        let reason = reason.strip_prefix("failed: ").unwrap_or(reason);
        log::info!("agent_worker: failed pane={pane_id} reason_chars={}", reason.chars().count());
        let mut provenance = crate::host::pane_lifecycle::Provenance {
            source: crate::host::pane_lifecycle::Source::Hook,
            agent_label: "worker".into(),
            session_id: None,
            raw_event: Some("WorkerFailed".into()),
        };
        for win in &mut self.windows {
            if let Some(pane) = win.panes.get_mut(&pane_id) {
                let agent = pane.agent().cloned();
                if let Some(agent) = &agent {
                    provenance.agent_label = agent.agent.clone();
                    provenance.session_id = agent.session_id.clone();
                }
                if let Some(terminal) = pane.as_terminal_mut() {
                    terminal.agent_completed = false;
                    terminal.fleet_done_unseen = false;
                }
                let _ = pane.set_agent(Some(plexi_protocol::PaneAgentState {
                    pane_id,
                    state: plexi_protocol::AgentState::Failed,
                    agent: agent
                        .as_ref()
                        .map(|a| a.agent.clone())
                        .unwrap_or_else(|| "worker".into()),
                    detail: Some(reason.into()),
                    session_id: agent.and_then(|a| a.session_id),
                }));
                break;
            }
        }
        self.emit_pane_lifecycle(
            pane_id,
            crate::host::pane_lifecycle::PaneLifecycleEvent::TurnFailed { provenance },
        );
        self.finish_agent_tool_waits(
            pane_id,
            json!({"ok":false,"pane_id":pane_id,"status":"failed","error":reason}),
        );
        self.refresh_portal_context_states();
        self.mark_workspace_dirty();
    }

    pub(crate) fn mark_agent_exited_unreported(&mut self, pane_id: u64, reason: &str) {
        log::info!("agent_worker: exited without report pane={pane_id}: {reason}");
        for win in &mut self.windows {
            if let Some(pane) = win.panes.get_mut(&pane_id) {
                let agent = pane.agent().cloned();
                if let Some(terminal) = pane.as_terminal_mut() {
                    terminal.agent_completed = false;
                    terminal.fleet_done_unseen = true;
                    terminal.fleet_seen = false;
                    terminal.fleet_since = crate::platform::clock::now_secs();
                }
                let _ = pane.set_agent(Some(plexi_protocol::PaneAgentState {
                    pane_id,
                    state: plexi_protocol::AgentState::ExitedUnreported,
                    agent: agent
                        .as_ref()
                        .map(|a| a.agent.clone())
                        .unwrap_or_else(|| "worker".into()),
                    detail: Some(reason.into()),
                    session_id: agent.and_then(|a| a.session_id),
                }));
                break;
            }
        }
        self.report_agent_attention(
            pane_id,
            &plexi_protocol::AgentState::ExitedUnreported,
            Some(reason),
        );
        self.refresh_portal_context_states();
        self.mark_workspace_dirty();
    }
}
