use super::*;

#[test]
fn terminal_process_activity_is_not_agent_activity() {
    use plexi_protocol::AgentState;
    let mut h = HostHarness::new();
    let id = h.add_focused_terminal();
    let pane = h.app.windows[0].panes.get_mut(&id).unwrap();
    pane.as_terminal_mut().unwrap().activity = Some(AgentState::Working);
    assert!(pane.agent().is_none());
    assert_eq!(pane.effective_activity(), None);
    let state = crate::host::context_state::compute_context_state(
        h.app.windows[0].context_id,
        h.app.router.as_slice(),
        &h.app.windows,
    );
    assert_eq!(state.active_agents, 0);

    for (agent_state, expected) in [
        (AgentState::Working, 1),
        (AgentState::Idle, 0),
        (AgentState::NeedsYou, 0),
        (AgentState::Failed, 0),
    ] {
        let pane = h.app.windows[0].panes.get_mut(&id).unwrap();
        pane.set_agent(Some(plexi_protocol::PaneAgentState {
            pane_id: id,
            state: agent_state.clone(),
            agent: "codex".to_string(),
            detail: None,
            session_id: None,
        }));
        assert_eq!(pane.effective_activity(), Some(&agent_state));
        let state = crate::host::context_state::compute_context_state(
            h.app.windows[0].context_id,
            h.app.router.as_slice(),
            &h.app.windows,
        );
        assert_eq!(state.active_agents, expected);
    }
}

#[test]
fn exited_agent_does_not_remain_working() {
    use plexi_protocol::{AgentState, PaneAgentState};
    let mut h = HostHarness::new();
    let id = h.add_focused_terminal();
    let pane = h.app.windows[0].panes.get_mut(&id).unwrap();
    pane.set_agent(Some(PaneAgentState {
        pane_id: id,
        state: AgentState::Working,
        agent: "codex".into(),
        detail: None,
        session_id: None,
    }));
    let terminal = pane.as_terminal_mut().unwrap();
    terminal.exited = true;
    terminal.exit_status = Some(crate::host::pane_lifecycle::ExitStatus::Code(0));
    assert_ne!(pane.effective_agent().unwrap().state, AgentState::Working);
    assert_ne!(pane.effective_activity(), Some(&AgentState::Working));
}

#[test]
#[ignore = "requires-pty"]
fn foreground_and_background_programs_are_not_agents() {
    use egui_term::BackendCommand;
    use plexi_protocol::AgentState;
    use std::time::{Duration, Instant};
    let mut h = HostHarness::new();
    let id = h.add_focused_terminal();
    for command in ["sleep 30\n", "sleep 30 & PLEXI_TEST_JOB=$!\n"] {
        h.terminal_backend(id)
            .process_command(BackendCommand::Write(command.as_bytes().to_vec()));
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
        loop {
            h.run_frames(1);
            let pane = h.app.windows[0].panes.get(&id).unwrap();
            if pane.as_terminal().unwrap().activity == Some(AgentState::Working) {
                assert!(pane.agent().is_none());
                assert_eq!(pane.effective_activity(), None);
                let state = crate::host::context_state::compute_context_state(
                    h.app.windows[0].context_id,
                    h.app.router.as_slice(),
                    &h.app.windows,
                );
                assert_eq!(state.active_agents, 0);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "process activity was not observed for {command:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        if command.starts_with("sleep 30 &") {
            h.terminal_backend(id)
                .process_command(BackendCommand::Write(
                    b"kill \"$PLEXI_TEST_JOB\"\n".to_vec(),
                ));
        } else {
            h.terminal_backend(id)
                .process_command(BackendCommand::Write(b"\x03".to_vec()));
        }
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
        loop {
            h.run_frames(1);
            if h.app.windows[0].panes[&id]
                .as_terminal()
                .unwrap()
                .activity
                .is_none()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "process did not exit for {command:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
#[ignore = "requires-pty"]
fn manually_launched_agent_exit_clears_working_report() {
    assert_manual_agent_exit(
        plexi_protocol::AgentState::Working,
        plexi_protocol::AgentState::Interrupted,
    );
}

#[test]
#[ignore = "requires-pty"]
fn manually_launched_idle_agent_exit_is_not_idle() {
    assert_manual_agent_exit(
        plexi_protocol::AgentState::Idle,
        plexi_protocol::AgentState::Idle,
    );
}

fn assert_manual_agent_exit(
    reported_state: plexi_protocol::AgentState,
    expected: plexi_protocol::AgentState,
) {
    use egui_term::BackendCommand;
    use plexi_protocol::PaneAgentState;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("codex");
    std::fs::copy("/bin/sleep", &fake).unwrap();
    let mut h = HostHarness::new();
    let id = h.add_focused_terminal();
    let command = format!("{} 30\n", fake.display());
    h.terminal_backend(id)
        .process_command(BackendCommand::Write(command.into_bytes()));
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    loop {
        h.run_frames(1);
        if h.app.windows[0].panes[&id]
            .as_terminal()
            .unwrap()
            .observed_agent
            .is_some()
        {
            break;
        }
        if Instant::now() >= deadline {
            let t = h.app.windows[0].panes[&id].as_terminal().unwrap();
            let fg = t.backend.foreground_pid();
            panic!("manual agent was not detected: shell={}, foreground={fg:?}, name={:?}, probe={:?}, tail={:?}",
                t.backend.child_pid(), fg.and_then(|p| crate::host::shell::get_pid_name(p as u32)), fg.map(|p| crate::host::shell::get_pid_agent_probe(p as u32)),
                t.backend.capture_lines(20));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    h.app.windows[0]
        .panes
        .get_mut(&id)
        .unwrap()
        .set_agent(Some(PaneAgentState {
            pane_id: id,
            state: reported_state.clone(),
            agent: "codex".into(),
            detail: None,
            session_id: None,
        }));
    h.terminal_backend(id)
        .process_command(BackendCommand::Write(b"\x03".to_vec()));
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    loop {
        h.run_frames(1);
        let pane = &h.app.windows[0].panes[&id];
        let terminal = pane.as_terminal().unwrap();
        if terminal.observed_agent.is_none() && terminal.activity.is_none() {
            let expected_state = if reported_state == plexi_protocol::AgentState::Idle {
                None
            } else {
                Some(expected.clone())
            };
            assert_eq!(
                pane.effective_agent().map(|a| a.state),
                expected_state,
                "shell={} fg={:?} last={:?} harness={:?} role={:?}",
                terminal.backend.child_pid(),
                terminal.backend.foreground_pid(),
                terminal.last_observed_agent,
                terminal.agent_harness,
                terminal.agent_role
            );
            assert_eq!(pane.effective_activity(), expected_state.as_ref());
            if reported_state == plexi_protocol::AgentState::Idle {
                assert!(pane.agent().is_none(), "the idle hook must be cleared");
                assert!(
                    terminal.build_saved_agent_session().is_none(),
                    "the plain shell must not restore as an agent"
                );
                assert!(
                    h.app
                        .fleet_history
                        .borrow()
                        .iter()
                        .any(|record| record.pane_id == id && record.harness == "codex"),
                    "the departed agent must remain in fleet history"
                );
            }
            break;
        }
        assert!(Instant::now() < deadline, "manual agent did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}
