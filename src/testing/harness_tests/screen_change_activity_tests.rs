use super::*;
use crate::host::pane::TerminalPane;
use plexi_protocol::AgentState;
use std::time::{Duration, Instant};

fn quiet_terminal(h: &mut HostHarness, dir: &std::path::Path) -> PaneId {
    let script = dir.join("quiet-cat.sh");
    std::fs::write(&script, "#!/bin/sh\nstty -echo\nexec cat\n").expect("write script");
    use std::os::unix::fs::PermissionsExt as _;
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    let _shell = crate::host::shell::set_test_shell_override(script.to_string_lossy());
    h.add_focused_terminal()
}

fn terminal(h: &mut HostHarness, pane: PaneId) -> &mut TerminalPane {
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .and_then(|pane| pane.as_terminal_mut())
        .expect("terminal pane")
}

/// Make the program print `line` and wait until it is on screen. No frame
/// runs, so only the test stamps PTY events, at instants it chooses.
fn print_line(h: &mut HostHarness, pane: PaneId, line: &str) {
    let before = h.terminal_backend(pane).visible_text_fingerprint();
    h.terminal_backend(pane)
        .process_command(egui_term::BackendCommand::Write(
            format!("{line}\r").into_bytes(),
        ));
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    while h.terminal_backend(pane).visible_text_fingerprint() == before {
        assert!(
            Instant::now() < deadline,
            "{line:?} never reached the screen"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn fresh(t: &mut TerminalPane) {
    t.last_agent_activity_at = None;
    t.last_pty_output_at = None;
    t.screen_fingerprint = None;
    end_host_induced_window(t);
}

fn output_at(t: &mut TerminalPane, at: Instant) {
    t.stamp_pty_event(at);
    t.observe_screen_change(at);
}

/// An agent with neither hook nor OSC 7501 whose whole banner landed in
/// the post-layout resize window has no activity of its own yet. Its
/// timer repaints of the same text must still settle it to Idle.
#[test]
fn identical_repaints_settle_an_agent_whose_banner_landed_in_a_host_window() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = quiet_terminal(&mut h, dir.path());
    let t0 = Instant::now();
    fresh(terminal(&mut h, pane));
    commit_resize_at(terminal(&mut h, pane), t0);
    print_line(&mut h, pane, "banner");
    output_at(terminal(&mut h, pane), t0 + Duration::from_millis(100));
    assert_eq!(
        terminal(&mut h, pane).last_agent_activity_at,
        None,
        "precondition: the banner landed inside the host window"
    );
    for k in 1..=5u32 {
        let at = t0 + Duration::from_secs(3) + Duration::from_millis(700) * k;
        output_at(terminal(&mut h, pane), at);
        assert_eq!(
            terminal(&mut h, pane).observed_output_state(at),
            AgentState::Idle,
            "identical repaint {k} must not read as Working"
        );
    }
}

/// An agent whose only visible change is a once-a-second counter is
/// working. The detector samples at 1 Hz, so a sample can land just
/// before the next tick of the counter: that must not read Idle.
#[test]
fn a_once_a_second_text_change_never_reads_idle() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = quiet_terminal(&mut h, dir.path());
    let t0 = Instant::now();
    fresh(terminal(&mut h, pane));
    for k in 0..6u32 {
        print_line(&mut h, pane, &format!("elapsed {k}s"));
        let at = t0 + Duration::from_secs(1) * k;
        output_at(terminal(&mut h, pane), at);
        for sample in [0, 500, 999, 1000, 1100] {
            let when = at + Duration::from_millis(sample);
            assert_eq!(
                terminal(&mut h, pane).observed_output_state(when),
                AgentState::Working,
                "a 1 Hz change read Idle {sample} ms after tick {k}"
            );
        }
    }
}
