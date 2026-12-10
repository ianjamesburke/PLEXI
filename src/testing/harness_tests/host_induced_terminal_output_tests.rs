use super::*;
use plexi_protocol::{AgentState, PaneAgentState};
use std::time::{Duration, Instant};

fn terminal(h: &mut HostHarness, id: PaneId) -> &mut crate::host::pane::TerminalPane {
    h.app.windows[0]
        .panes
        .get_mut(&id)
        .and_then(|pane| pane.as_terminal_mut())
        .expect("terminal pane")
}

/// An idle agent: a hook Idle older than `HOOK_AGENT_FRESHNESS`, settled
/// output, and no host-induced window open.
fn idle_agent_with_stale_hook(t: &mut crate::host::pane::TerminalPane) {
    let now = Instant::now();
    t.agent = Some(PaneAgentState {
        pane_id: t.id,
        state: AgentState::Idle,
        agent: "codex".to_string(),
        detail: None,
        session_id: None,
    });
    t.agent_reported_at =
        Some(now - crate::host::pane::HOOK_AGENT_FRESHNESS - Duration::from_secs(1));
    t.last_agent_activity_at = Some(now - Duration::from_secs(5));
    end_host_induced_window(t);
    t.observed_agent = None;
}

/// A burst of PTY events at `at`, then the observed-agent synthesis
/// `tick_terminal_activity` runs for a known agent in the foreground. The
/// caller picks `at` against the window it opened, never a fresh
/// `Instant::now()` a loaded runner can push past it (stint 1484).
fn burst_then_observe(t: &mut crate::host::pane::TerminalPane, at: Instant) {
    for _ in 0..5 {
        t.record_pty_event(at);
    }
    let state = t.observed_output_state(at);
    t.set_observed_agent(Some(PaneAgentState {
        pane_id: t.id,
        state,
        agent: "codex".to_string(),
        detail: None,
        session_id: None,
    }));
}

fn frame_at_width(h: &mut HostHarness, width: f32) {
    h.frame(RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(width, 800.0),
        )),
        ..Default::default()
    });
}

/// A freshly spawned agent whose whole boot output lands inside
/// host-induced windows (its first layout resize and the focus it takes)
/// has no agent activity stamp at all. It must still settle to Idle once
/// the PTY has been quiet for `OBSERVED_AGENT_SETTLE`, or an observed boot
/// never completes (hosted CI: `agent_spawn_completes_from_observed_codex_boot`).
#[test]
fn boot_output_only_inside_host_induced_windows_still_settles() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let t = terminal(&mut h, term);
    let start = Instant::now();
    t.last_agent_activity_at = None;
    t.last_pty_output_at = None;
    commit_resize_at(t, start);
    t.record_pty_event(start);
    assert!(
        t.last_agent_activity_at.is_none(),
        "precondition: the boot output was attributed to the host"
    );
    let later = start + crate::host::pane::OBSERVED_AGENT_SETTLE + Duration::from_millis(1);
    assert!(!t.host_induced_quiet(later));
    assert_eq!(
        t.observed_output_state(later),
        AgentState::Idle,
        "a PTY quiet for the settle window is idle even when every byte was host-induced"
    );
    assert_eq!(
        t.observed_output_state(start + Duration::from_millis(100)),
        AgentState::Working,
        "inside the settle window it is still drawing"
    );
}

/// Stint 1438: a focus change writes nothing to the PTY (egui_term has
/// no focus-in/out reporting), so it opens no host-induced window, and an
/// idle agent with nothing to say stays Idle across it.
#[test]
fn focus_change_opens_no_host_window_and_idle_agent_stays_idle() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let other = h.app.windows[0]
        .panes
        .keys()
        .copied()
        .find(|id| *id != term)
        .expect("the view pane the terminal split from");
    h.app.reconcile_focus_logging(Duration::ZERO);
    idle_agent_with_stale_hook(terminal(&mut h, term));
    let commit_before = terminal(&mut h, term).backend.last_resize_commit_at();

    h.focus_pane(other);
    h.app.reconcile_focus_logging(Duration::ZERO);
    h.focus_pane(term);
    h.app.reconcile_focus_logging(Duration::ZERO);
    let t = terminal(&mut h, term);
    assert_eq!(
        t.backend.last_resize_commit_at(),
        commit_before,
        "a focus change is not host-induced PTY output"
    );
    let state = t.observed_output_state(Instant::now());
    t.set_observed_agent(Some(PaneAgentState {
        pane_id: t.id,
        state,
        agent: "codex".to_string(),
        detail: None,
        session_id: None,
    }));
    assert_eq!(t.effective_agent_state().0, AgentState::Idle);
}

#[test]
fn resize_commit_then_burst_keeps_idle_agent_idle() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    for _ in 0..4 {
        frame_at_width(&mut h, 1280.0);
    }
    idle_agent_with_stale_hook(terminal(&mut h, term));
    let commits_before = h.terminal_backend(term).resize_commits();

    // Stop on the committing frame: the window it opens is short, so the
    // assertion must not wait behind extra frames on a loaded machine.
    h.app.resize_clock.set(Instant::now());
    let mut committed = false;
    for _ in 0..6 {
        h.app.resize_clock.advance(egui_term::RESIZE_SETTLE);
        frame_at_width(&mut h, 900.0);
        if h.terminal_backend(term).resize_commits() > commits_before {
            committed = true;
            break;
        }
    }
    assert!(committed, "narrowing the window commits a terminal resize");
    // Judge the burst at the instant the commit opened the window, not at
    // a fresh wall clock: on a loaded runner more than the window can pass
    // between that frame and these lines (stint 1484).
    let t = terminal(&mut h, term);
    let opened = t
        .backend
        .last_resize_commit_at()
        .expect("a committed resize opens the host-induced window");
    assert!(t.host_induced_quiet(opened));
    // The terminal runs a real shell. On a slow runner its own output (a
    // late prompt) can be drained in a commit frame before that frame
    // opens the window, which stamps real activity next to the burst.
    // Restate the idle agent at the commit instant, keeping the window
    // the commit opened (stint 1484, hosted run 43594508813).
    t.last_agent_activity_at = Some(opened - Duration::from_secs(5));
    t.last_pty_output_at = Some(opened - Duration::from_secs(5));
    burst_then_observe(t, opened);

    assert_eq!(t.effective_agent_state().0, AgentState::Idle);
}

#[test]
fn genuine_burst_without_or_after_host_window_shows_working() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let t = terminal(&mut h, term);

    idle_agent_with_stale_hook(t);
    burst_then_observe(t, Instant::now());
    assert_eq!(
        t.effective_agent_state().0,
        AgentState::Working,
        "output with no host-induced event is agent activity"
    );

    idle_agent_with_stale_hook(t);
    let now = Instant::now();
    commit_resize_at(
        t,
        now - crate::host::pane::HOST_INDUCED_QUIET - Duration::from_millis(1),
    );
    burst_then_observe(t, now);
    assert_eq!(
        t.effective_agent_state().0,
        AgentState::Working,
        "output after the quiet window closes is agent activity"
    );
}

/// Stint 1438 (hosted CI failure in
/// `stale_hook_idle_yields_to_observed_working_and_settles_back`): an
/// open host-induced window must not let a stale hook Idle hide an agent
/// the observed detector reports Working.
#[test]
fn observed_working_beats_stale_hook_idle_inside_host_window() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let t = terminal(&mut h, term);
    idle_agent_with_stale_hook(t);
    t.set_observed_agent(Some(PaneAgentState {
        pane_id: term,
        state: AgentState::Working,
        agent: "codex".to_string(),
        detail: None,
        session_id: None,
    }));
    assert_eq!(t.effective_agent_state().0, AgentState::Working);

    // A window still open whenever the state is read, however slow the
    // runner: the claim is about an open window (stint 1484).
    commit_resize_at(t, Instant::now() + Duration::from_secs(3600));
    assert_eq!(
        t.effective_agent_state().0,
        AgentState::Working,
        "a host-induced window never turns observed Working into the stale hook Idle"
    );
}

/// Stint 1438: an agent that is already working keeps producing output
/// through a resize drag, where every committed resize re-opens the
/// window. That output is the agent's, so the pane stays Working. The
/// clock is driven explicitly, so runner speed does not matter.
#[test]
fn working_agent_output_through_a_resize_drag_stays_working() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let t = terminal(&mut h, term);
    let start = Instant::now();
    t.agent = None;
    end_host_induced_window(t);
    t.last_agent_activity_at = None;
    t.record_pty_event(start);
    assert_eq!(t.observed_output_state(start), AgentState::Working);

    // A three-second drag: a resize commit every 100 ms, agent output
    // right after each one.
    let mut now = start;
    for step in 1..=30 {
        now = start + Duration::from_millis(100 * step);
        commit_resize_at(t, now);
        t.record_pty_event(now + Duration::from_millis(10));
    }
    let end = now + Duration::from_millis(20);
    assert_eq!(
        t.observed_output_state(end),
        AgentState::Working,
        "a working agent's output during a resize drag is agent activity"
    );
}

/// Codex round 5: an agent whose boot settled with no activity of its own
/// stays Idle through a later resize redraw.
#[test]
fn agent_settled_without_activity_stays_idle_through_a_resize_redraw() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let t = terminal(&mut h, term);
    let boot = Instant::now();
    t.last_agent_activity_at = None;
    t.last_pty_output_at = None;
    t.last_screen_change_at = None;
    commit_resize_at(t, boot);
    t.record_pty_event(boot);
    let settled = boot + crate::host::pane::OBSERVED_AGENT_SETTLE + Duration::from_millis(1);
    assert_eq!(t.observed_output_state(settled), AgentState::Idle);
    assert_eq!(t.last_agent_activity_at, None, "precondition: no activity");

    commit_resize_at(t, settled);
    t.record_pty_event(settled + Duration::from_millis(30));
    assert_eq!(
        t.observed_output_state(settled + Duration::from_millis(100)),
        AgentState::Idle,
        "a resize redraw is not activity for an agent that already settled"
    );
}

/// The quiet window is derived from the commit: nothing else has to run.
#[test]
fn a_commit_alone_opens_the_host_induced_window() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let t = terminal(&mut h, term);
    let at = Instant::now() + Duration::from_secs(5);
    assert!(!t.host_induced_quiet(at));
    commit_resize_at(t, at);
    assert!(t.host_induced_quiet(at));
    assert!(!t.host_induced_quiet(at + crate::host::pane::HOST_INDUCED_QUIET));
}

/// One held size committed by the settle pass, with the window hidden or
/// the terminal covered, keeps an idle agent Idle through its repaint.
fn hold_a_new_size_then_settle(h: &mut HostHarness, term: PaneId) -> Instant {
    let t0 = Instant::now();
    h.app.resize_clock.set(t0);
    let backend = &mut h.app.windows[0]
        .panes
        .get_mut(&term)
        .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
        .expect("live terminal")
        .backend;
    let (cols, lines) = backend.committed_grid();
    backend.observe_layout(
        egui_term::Size {
            width: f32::from(cols + 2) * 8.0,
            height: f32::from(lines) * 16.0,
        },
        egui_term::Size {
            width: 8.0,
            height: 16.0,
        },
        t0,
    );
    h.app.resize_clock.advance(egui_term::RESIZE_SETTLE);
    h.hidden_frame();
    t0 + egui_term::RESIZE_SETTLE
}

#[test]
fn idle_agent_stays_idle_through_a_commit_made_while_hidden() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    for _ in 0..4 {
        frame_at_width(&mut h, 1280.0);
    }
    idle_agent_with_stale_hook(terminal(&mut h, term));
    let commits = h.terminal_backend(term).resize_commits();
    let committed_at = hold_a_new_size_then_settle(&mut h, term);
    assert_eq!(h.terminal_backend(term).resize_commits(), commits + 1);
    let t = terminal(&mut h, term);
    t.last_agent_activity_at = Some(committed_at - Duration::from_secs(5));
    t.last_pty_output_at = Some(committed_at - Duration::from_secs(5));
    burst_then_observe(t, committed_at + Duration::from_millis(30));
    assert_eq!(t.effective_agent_state().0, AgentState::Idle);
}

#[test]
fn idle_agent_stays_idle_through_a_commit_made_while_covered() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    for _ in 0..4 {
        frame_at_width(&mut h, 1280.0);
    }
    idle_agent_with_stale_hook(terminal(&mut h, term));
    h.focus_pane(term);
    h.app
        .launch_view_by_id_with_layout("text-editor", Some("overlay".into()), &[], None)
        .expect("overlay launch");
    let committed_at = hold_a_new_size_then_settle(&mut h, term);
    h.app.windows[0].pop_overlay(term).expect("overlay closes");
    let t = terminal(&mut h, term);
    assert_eq!(t.backend.last_resize_commit_at(), Some(committed_at));
    t.last_agent_activity_at = Some(committed_at - Duration::from_secs(5));
    t.last_pty_output_at = Some(committed_at - Duration::from_secs(5));
    // The first PTY output after the overlay closes.
    burst_then_observe(t, committed_at + Duration::from_millis(30));
    assert_eq!(t.effective_agent_state().0, AgentState::Idle);
}

/// The PTY drain reaches a covered terminal, so its redraw is judged when
/// it happens instead of landing as activity after the overlay closes.
#[test]
fn pty_output_from_a_covered_terminal_is_observed() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    for _ in 0..4 {
        frame_at_width(&mut h, 1280.0);
    }
    h.focus_pane(term);
    h.app
        .launch_view_by_id_with_layout("text-editor", Some("overlay".into()), &[], None)
        .expect("overlay launch");
    let covered = |h: &mut HostHarness| {
        h.app.windows[0]
            .panes
            .get_mut(&term)
            .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
            .expect("covered terminal")
            .last_pty_output_at
    };
    h.hidden_frame();
    let before = covered(&mut h);
    h.app.windows[0]
        .panes
        .get_mut(&term)
        .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
        .expect("covered terminal")
        .backend
        .process_command(egui_term::BackendCommand::Write(b"echo covered\r".to_vec()));
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    while covered(&mut h) == before {
        assert!(
            Instant::now() < deadline,
            "covered terminal output was not drained"
        );
        std::thread::sleep(Duration::from_millis(10));
        h.hidden_frame();
    }
}

/// The 1231 property stays: an idle agent's repaint right after a resize
/// commit does not count as activity, judged on an explicit clock.
#[test]
fn idle_agent_repaint_after_resize_commit_stays_idle() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let t = terminal(&mut h, term);
    let start = Instant::now();
    t.last_agent_activity_at = Some(start);
    t.last_pty_output_at = Some(start);
    let resize = start + Duration::from_secs(5);
    commit_resize_at(t, resize);
    t.record_pty_event(resize + Duration::from_millis(30));
    t.record_pty_event(resize + Duration::from_millis(60));
    assert_eq!(
        t.observed_output_state(resize + Duration::from_millis(100)),
        AgentState::Idle,
        "an idle agent's SIGWINCH repaint is not activity"
    );
}
