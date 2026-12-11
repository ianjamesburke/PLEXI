//! Terminal activity ticks, PTY events and terminal-driven pane naming.

use crate::app::PlexiApp;
use crate::host::pane::ObservedAgentProcess;
use crate::host::pane_lifecycle::ExitStatus;
use crate::host::pane_lifecycle::PaneLifecycleEvent;
use egui_term::PtyEvent;

impl PlexiApp {
    /// Poll host-observed terminal activity for every terminal pane (1 Hz,
    /// called from the throttled block in the render loop). Working = a
    /// foreground process other than the shell holds the PTY (`tcgetpgrp`),
    /// Blocked = the shell exited, None = shell sitting at its prompt.
    ///
    /// The same pass synthesizes the host-observed half of the agent detector
    /// (`TerminalPane::observed_agent`): when a known agent binary is the PTY
    /// foreground-group leader, the pane's agent identity comes from the
    /// process name (or an interpreter's script argv) and its state from the
    /// PTY output settle. This covers both a hook-silent boot and a stale hook
    /// Idle that contradicts sustained fresh PTY activity.
    pub(in crate::app) fn tick_terminal_activity(&mut self) {
        use plexi_protocol::AgentState;
        let mut transitions = Vec::new();
        let mut departed_history = Vec::new();
        let mut exited_agents = Vec::new();
        let mut live_agents = Vec::new();
        let mut observed_dirty = false;
        for window in self.windows.iter_mut() {
            let context_name = self
                .router
                .iter()
                .find(|c| c.context_id == window.context_id)
                .map(|c| c.name.displayed().to_string())
                .unwrap_or_default();
            for (pane_id, pane) in window.panes.iter_mut() {
                let Some(t) = pane.as_terminal_mut() else {
                    continue;
                };
                if t.is_standby() {
                    continue;
                }
                let shell_pid = t.backend.child_pid();
                let fg = t.backend.foreground_pid();
                let children = crate::host::shell::pid_child_count(shell_pid);
                // The known agent leading the PTY foreground group, if any:
                // the detector's identity for this tick.
                let fg_agent = if t.exited {
                    None
                } else {
                    fg.filter(|fg| *fg != shell_pid as i32).and_then(|fg| {
                        match crate::host::shell::get_pid_agent_probe(fg as u32) {
                            crate::host::shell::AgentProcessProbe::Known(agent) => Some(agent),
                            crate::host::shell::AgentProcessProbe::UnsupportedInterpreter {
                                ..
                            }
                            | crate::host::shell::AgentProcessProbe::Unknown => None,
                        }
                    })
                };
                // What the pane shows before this tick. A tick publishes at
                // most one change to it, read after every input is updated.
                let shown_at_start = t.shown_agent().map(|a| (a.agent, a.state));
                let mut published = false;
                let new = if t.exited {
                    Some(AgentState::Blocked)
                } else {
                    // Two independent signals; either one means a command is
                    // running. fg pgid covers foreground jobs; the children
                    // check covers shells whose job-control behavior doesn't
                    // move the fg pgid, plus backgrounded servers.
                    // A failed child count is unknown, not "nothing running":
                    // keep the last observation until a count succeeds.
                    if fg.is_some_and(|fg| fg != shell_pid as i32) {
                        Some(AgentState::Working)
                    } else {
                        match &children {
                            Ok(n) => (*n > 0).then_some(AgentState::Working),
                            Err(_) => t.activity.clone(),
                        }
                    }
                };
                if let Some(launch) = t.agent_launch.clone() {
                    if t.observe_agent_launch(fg, &children, fg_agent) {
                        log::info!(
                            "agent launch: pane {pane_id} {:?} ended after {:?} (seen running: {})",
                            launch.kind,
                            launch.started.elapsed(),
                            launch.seen_running
                        );
                    } else if let Err(error) = &children {
                        log::info!(
                            "agent launch: pane {pane_id} children unknown ({error}); launch kept"
                        );
                    }
                }
                if new != t.activity {
                    log::info!(
                        "terminal activity: pane {} {:?} -> {:?} (shell_pid={}, fg_pgid={:?})",
                        pane_id,
                        t.activity,
                        new,
                        shell_pid,
                        fg
                    );
                    t.activity = new;
                }

                // OSC 7501 describes arbitrary programs. Its state can refine
                // an identified agent, but generic program activity is not
                // itself evidence of agent identity.
                let reported =
                    crate::program_status::reported_agent_state(*pane_id, &t.program_status)
                        .and_then(|mut report| {
                            let known = report.agent == "claude-code"
                                || crate::host::shell::known_agent_process(&report.agent).is_some();
                            let identity = t
                                .agent
                                .as_ref()
                                .map(|a| a.agent.as_str())
                                .or_else(|| t.observed_agent.as_ref().map(|a| a.agent.as_str()))
                                .or(t.agent_harness.as_deref())
                                .or(t.agent_role.as_deref())
                                .or_else(|| t.reported_7501.as_ref().map(|a| a.agent.as_str()));
                            if !known && identity.is_none() {
                                return None;
                            }
                            if !known {
                                report.agent = identity.unwrap_or_default().to_owned();
                            }
                            Some(report)
                        });
                let reported_changed = match (&t.reported_7501, &reported) {
                    (None, None) => false,
                    (Some(a), Some(b)) => {
                        a.agent != b.agent || a.state != b.state || a.detail != b.detail
                    }
                    _ => true,
                };
                if reported_changed {
                    log::info!(
                        "program_status: pane {} agent {:?} -> {:?}",
                        pane_id,
                        t.reported_7501
                            .as_ref()
                            .map(|a| (&a.agent, &a.state, &a.detail)),
                        reported.as_ref().map(|a| (&a.agent, &a.state, &a.detail)),
                    );
                    if let Some(agent) = &reported {
                        transitions.push((*pane_id, agent.clone()));
                        published = true;
                    }
                    t.set_reported_7501(reported);
                    observed_dirty = true;
                }

                let observed = if t.exited {
                    None
                } else {
                    fg_agent.map(|agent| {
                        // A TUI that has stopped redrawing on its own is
                        // sitting at its prompt; host-induced repaints
                        // (a committed resize) do not count (stints 1231, 1438).
                        plexi_protocol::PaneAgentState {
                            pane_id: *pane_id,
                            state: t.observed_output_state(std::time::Instant::now()),
                            agent: t.agent_role.clone().unwrap_or_else(|| agent.to_string()),
                            detail: None,
                            session_id: None,
                        }
                    })
                };
                // A shell can regain the foreground while its agent is suspended.
                // Keep tracking that process until the kernel confirms its exit.
                let departed = if let Some((pid, agent)) = fg.zip(observed.as_ref()) {
                    if let Some(process) = ObservedAgentProcess::new(pid as u32, &agent.agent) {
                        t.last_observed_agent = Some(process);
                    }
                    live_agents.push(*pane_id);
                    None
                } else if !t.exited
                    && t.last_observed_agent
                        .as_ref()
                        .is_some_and(ObservedAgentProcess::has_exited)
                {
                    t.last_observed_agent.take()
                } else {
                    None
                };
                if let Some(departed) = departed {
                    exited_agents.push(*pane_id);
                    let hand_launched = t.parent_pane_id.is_none()
                        && t.is_desktop_granted()
                        && !t
                            .spawned_by
                            .as_deref()
                            .is_some_and(|s| s.starts_with("agent:") || s.starts_with("team:"))
                        && !self
                            .pane_results
                            .get(pane_id)
                            .is_some_and(|r| r.schema.is_some())
                        && !self
                            .team_runs
                            .iter()
                            .any(|run| run.members.iter().any(|(id, _)| id == pane_id));
                    if t.agent.as_ref().is_some_and(|hook| {
                        hook.state == AgentState::Idle && hook.agent == departed.name
                    }) && hand_launched
                    {
                        if let Some(record) = t.build_history_record(
                            window.context_id,
                            &context_name,
                            window.path.clone(),
                        ) {
                            departed_history.push(record);
                        }
                        t.agent = None;
                        t.agent_reported_at = None;
                        t.agent_harness = None;
                        t.agent_role = None;
                        t.claude_memory = None;
                        t.definition_source = None;
                        t.agent_session_id = None;
                        t.set_reported_7501(None);
                        log::info!("observed agent: pane {pane_id} agent process exited; cleared idle hand-launched agent");
                        observed_dirty = true;
                    } else if let Some(hook) = t.agent.as_mut().filter(|hook| {
                        matches!(
                            hook.state,
                            AgentState::Working | AgentState::Blocked | AgentState::NeedsYou
                        ) && hook.agent == departed.name
                    }) {
                        if matches!(hook.state, AgentState::Blocked | AgentState::NeedsYou) {
                            hook.detail = None;
                            t.last_blocked_reason = None;
                        }
                        hook.state = AgentState::Interrupted;
                        log::info!(
                            "observed agent: pane {pane_id} agent process exited; marking {:?}",
                            hook.state
                        );
                        transitions.push((*pane_id, hook.clone()));
                        published = true;
                        observed_dirty = true;
                    }
                }
                let was_stale_idle_fallback = t.agent.as_ref().is_some_and(|hook| {
                    hook.state == AgentState::Idle
                        && t.agent_reported_at.is_some_and(|reported| {
                            reported.elapsed() >= crate::host::pane::HOOK_AGENT_FRESHNESS
                        })
                        && t.observed_agent.as_ref().is_some_and(|observed| {
                            observed.agent == hook.agent && observed.state == AgentState::Working
                        })
                });
                let is_stale_idle_fallback = t.agent.as_ref().is_some_and(|hook| {
                    hook.state == AgentState::Idle
                        && t.agent_reported_at.is_some_and(|reported| {
                            reported.elapsed() >= crate::host::pane::HOOK_AGENT_FRESHNESS
                        })
                        && observed.as_ref().is_some_and(|observed| {
                            observed.agent == hook.agent && observed.state == AgentState::Working
                        })
                });
                let changed = match (&t.observed_agent, &observed) {
                    (None, None) => false,
                    (Some(a), Some(b)) => a.agent != b.agent || a.state != b.state,
                    _ => true,
                };
                if changed {
                    let identity_changed = t.observed_agent.as_ref().map(|a| &a.agent)
                        != observed.as_ref().map(|a| &a.agent);
                    let previous = t
                        .observed_agent
                        .as_ref()
                        .map(|a| (a.agent.clone(), a.state.clone()));
                    let next = observed
                        .as_ref()
                        .map(|a| (a.agent.clone(), a.state.clone()));
                    let shown_changed = t.set_observed_agent(observed.clone());
                    // A guess the pane does not show (a fresh hook or an OSC 7501
                    // report outranks it) publishes nothing and saves nothing:
                    // it would only churn the lifecycle stream and the workspace.
                    if shown_changed || identity_changed {
                        log::info!(
                            "observed agent: pane {pane_id} {previous:?} -> {next:?} (fg_pgid={fg:?})"
                        );
                        if is_stale_idle_fallback && !was_stale_idle_fallback {
                            log::info!(
                                "observed agent: pane {pane_id} stale hook idle yielded to corroborated working"
                            );
                        } else if was_stale_idle_fallback && !is_stale_idle_fallback {
                            log::info!(
                                "observed agent: pane {pane_id} corroborated working settled; returning to hook idle"
                            );
                        }
                        observed_dirty = true;
                    } else {
                        log::debug!(
                            "observed agent: pane {pane_id} {previous:?} -> {next:?} outranked; not shown"
                        );
                    }
                }
                // A cleared report or a changed observation hands the pane to
                // whatever it shows now: publish that once, from the state at
                // the end of the tick, never a value read before the
                // observation updated (stint 1508). An agent that left shows
                // nothing, so nothing is published for it.
                let shown_now = t.shown_agent();
                if !published
                    && shown_now
                        .as_ref()
                        .map(|a| (a.agent.clone(), a.state.clone()))
                        != shown_at_start
                {
                    if let Some(shown) = shown_now {
                        transitions.push((*pane_id, shown));
                    }
                }
            }
        }
        for pane_id in exited_agents {
            self.withdraw_exited_agent_attention(pane_id);
        }
        for record in departed_history {
            if let Err(error) = crate::workspace::append_agent_history(&record) {
                log::warn!(
                    "agent_history: failed to append departed run for pane {}: {error}",
                    record.pane_id
                );
            }
            self.fleet_history.borrow_mut().push(record);
        }
        if observed_dirty {
            self.mark_workspace_dirty();
        }
        for pane_id in live_agents {
            self.note_agent_relaunched(pane_id);
        }
        for (pane_id, agent) in transitions {
            self.emit_observed_agent_transition(pane_id, &agent);
            if agent.state == AgentState::Idle {
                self.flush_pending_child_results_if_idle(pane_id);
            }
        }
    }

    pub(in crate::app) fn drain_pty_events(&mut self) {
        self.observe_pane_spawns();
        let mut panes_to_close: Vec<u64> = Vec::new();
        let mut panes_with_output: std::collections::BTreeSet<u64> =
            std::collections::BTreeSet::new();

        while let Ok((id, event)) = self.pty_event_rx.try_recv() {
            // Every event on this channel — `Wakeup` above all, which fires
            // whenever the terminal processes new PTY output — is evidence the
            // pane is still producing. `pane send --submit` waits for a quiet
            // window in this stamp before it presses Enter, so it must be taken
            // for the whole event stream, not the two variants matched below.
            if let Some(term) = self
                .windows
                .iter_mut()
                .find_map(|win| win.panes.get_mut(&id))
                .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
            {
                // Every event stamps send --submit settling; whether it is agent
                // activity is decided once the batch is drained, from the screen.
                term.stamp_pty_event(std::time::Instant::now());
                panes_with_output.insert(id);
            }
            match &event {
                PtyEvent::Exit(pty_status) => {
                    // A report or result the process sent before it ended was
                    // queued before its acknowledgement, so it is here by now
                    // and is served first.
                    self.drain_pane_cmd_channel();
                    let status = ExitStatus::from(*pty_status);
                    let mut newly_exited = false;
                    let subcontext_ids: std::collections::HashSet<u64> = self
                        .router
                        .iter()
                        .filter(|c| c.parent_id.is_some())
                        .map(|c| c.context_id)
                        .collect();
                    for win in &mut self.windows {
                        let is_subcontext = subcontext_ids.contains(&win.context_id);
                        if let Some(pane) = win.panes.get_mut(&id) {
                            let covered = pane.as_terminal().is_none();
                            if let Some(t) = pane.terminal_incarnation_mut() {
                                newly_exited = !t.exited;
                                let (prior_agent_state, prior_agent_detail) =
                                    t.effective_agent_state();
                                t.exited = true;
                                t.exit_status = Some(status);
                                t.program_status
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .on_process_exit();
                                let is_agent_or_subcontext = is_subcontext
                                    || t.parent_pane_id.is_some()
                                    || t.agent_harness.is_some()
                                    || t.agent_role.is_some();
                                log::info!(
                                    "pty: pane {id} process exited status={status:?} ephemeral={} is_agent_or_subcontext={is_agent_or_subcontext}",
                                    t.ephemeral
                                );
                                if newly_exited && t.is_agent_pane() {
                                    let (state, detail) = t.effective_agent_state();
                                    if (prior_agent_state != state || prior_agent_detail != detail)
                                        && state == plexi_protocol::AgentState::Failed
                                        && detail.as_deref() == Some(status.summary().as_str())
                                    {
                                        log::info!("agents: pane {id} effective state overridden to Failed on {}", status.summary());
                                    }
                                }
                                // Stint 0765 / 0802: ephemeral agent/sub-context panes only
                                // self-close on clean exit (0); non-zero or signal-terminated
                                // crashes stay open in Error state for debugging and prevent
                                // `collapse_subcontext_if_empty` from hiding the failed run.
                                if t.ephemeral {
                                    if covered {
                                        // Closing the slot would take the person's overlay with it.
                                        log::info!("pty: pane {id} exited under an overlay; its exit rule waits for the overlay to close");
                                    } else if status.is_failure() && is_agent_or_subcontext {
                                        t.agent = None;
                                        t.observed_agent = None;
                                        log::info!(
                                            "pty: retaining ephemeral pane {id} open after non-zero exit ({status:?})"
                                        );
                                    } else {
                                        panes_to_close.push(id);
                                    }
                                }
                            }
                            break;
                        }
                    }
                    if newly_exited {
                        self.withdraw_exited_agent_attention(id);
                        self.emit_pane_lifecycle(id, PaneLifecycleEvent::Exited { status });
                    }
                }
                PtyEvent::Title(title) => {
                    if let Some(cmd) = title.strip_prefix("plexi:") {
                        match cmd {
                            "close" => panes_to_close.push(id),
                            _ => log::debug!(
                                "pty: unknown plexi command chars={}",
                                cmd.chars().count()
                            ),
                        }
                    } else {
                        let title_trimmed = title.trim();
                        let osc_enabled = self.config.osc_pane_title_enabled();
                        for win in &mut self.windows {
                            if let Some(pane) = win.panes.get_mut(&id) {
                                if let Some(t) = pane.as_terminal_mut() {
                                    // Always track the raw OSC 2 title for event logging,
                                    // independent of osc_enabled and name_locked.
                                    t.pty_title = if title_trimmed.is_empty() {
                                        None
                                    } else {
                                        Some(title_trimmed.to_string())
                                    };
                                    if osc_enabled {
                                        if t.name_locked || t.agent_role.is_some() {
                                            log::debug!(
                                                "osc_title: pane {id} name locked or agent pane, skipping"
                                            );
                                        } else {
                                            let is_empty = title_trimmed.is_empty();
                                            let already_matches = match &t.name {
                                                None => is_empty,
                                                Some(curr) => !is_empty && curr == title_trimmed,
                                            };
                                            if !already_matches {
                                                let had_placeholder = t.placeholder_title.is_some();
                                                t.name = if is_empty {
                                                    None
                                                } else {
                                                    Some(title_trimmed.to_string())
                                                };
                                                log::info!(
                                                    "osc_title: pane={id} title_chars={} placeholder_present={had_placeholder}",
                                                    title_trimmed.chars().count()
                                                );
                                            }
                                        }
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // One screen read per pane per drain: output that left the text on
        // screen as it was (a timer repaint) is not agent activity.
        let now = std::time::Instant::now();
        for pane_id in panes_with_output {
            if let Some(term) = self
                .windows
                .iter_mut()
                .find_map(|win| win.panes.get_mut(&pane_id))
                .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
            {
                term.observe_screen_change(now);
            }
        }
        // The parent hears of an exit before an ephemeral pane is closed.
        self.notify_parents_of_child_states();
        for pane_id in panes_to_close {
            self.close_pane_by_id(pane_id);
        }
        self.refresh_portal_context_states();
    }

    /// Apply an inline pane name immediately after spawn. Sets `name_locked` so
    /// OSC title sequences don't overwrite the explicit label.
    pub(crate) fn apply_inline_pane_name(&mut self, pane_id: u64, pane_name: &str) {
        log::info!("pane_ipc: spawn_pane: applying inline name={pane_name:?} to pane_id={pane_id}");
        for win in &mut self.windows {
            if let Some(pane) = win.panes.get_mut(&pane_id) {
                if let Some(t) = pane.as_terminal_mut() {
                    t.name_locked = true;
                    t.name = Some(pane_name.to_string());
                    return;
                }
            }
        }
        log::warn!(
            "pane_ipc: spawn_pane: could not apply name to pane_id={pane_id} (not found or not a terminal)"
        );
    }

    /// Resolve the repository anchor directory for a `plexi pane new --worktree`
    /// request: explicit `--cwd` wins, then named-context root, then the calling
    /// pane's repo root / cwd / context root, then the active window's focused
    /// pane or active context root.
    pub(crate) fn resolve_worktree_anchor(
        &self,
        spec: &crate::app::launch_spec::PaneLaunchSpec,
    ) -> std::path::PathBuf {
        if let Some(ref cwd) = spec.cwd {
            return cwd.clone();
        }
        if let Some(ctx_name) = spec.context_name.as_deref().filter(|c| !c.is_empty()) {
            if let Some(ctx) = self.router.iter().find(|c| c.name == ctx_name) {
                return ctx.root.clone();
            }
        }
        if let Some(from_id) = spec.from_pane_id {
            if let Some(wt) = self.pane_worktrees.get(&from_id) {
                return wt.repo_root.clone();
            }
            if let Some((win_idx, tile)) = self.find_pane_in_any_window(from_id) {
                if let Some(cwd) = self.windows[win_idx].get_focused_pane_cwd(tile) {
                    return cwd;
                }
                let ctx_id = self.windows[win_idx].context_id;
                if let Some(ctx) = self.router.iter().find(|c| c.context_id == ctx_id) {
                    return ctx.root.clone();
                }
            }
        }
        let active = self.active_window;
        if let Some(win) = self.windows.get(active) {
            if let Some(tile) = win.focused_pane.or(win.tree.root) {
                if let Some(egui_tiles::Tile::Pane(pid)) = win.tree.tiles.get(tile) {
                    if let Some(wt) = self.pane_worktrees.get(pid) {
                        return wt.repo_root.clone();
                    }
                }
                if let Some(cwd) = win.get_focused_pane_cwd(tile) {
                    return cwd;
                }
            }
            let ctx_id = win.context_id;
            if let Some(ctx) = self.router.iter().find(|c| c.context_id == ctx_id) {
                return ctx.root.clone();
            }
        }
        self.router.active().root.clone()
    }
}
