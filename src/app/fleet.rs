//! Host snapshot and actions for the shared Agents view.
use super::PlexiApp;
use crate::agent::fleet::{AgentInput, AgentsView, BlockedOn};
use plexi_protocol::FleetFilter;
use plexi_protocol::{AgentBlockedReason, AgentState};

/// What carried a prompt to the agent (stint 2094).
#[derive(Debug, Clone, Copy)]
pub(crate) enum TurnSource<'a> {
    /// The harness's prompt hook (`UserPromptSubmit`, `before_agent_start`).
    Hook(&'a str),
    /// The host's Enter for `pane send --submit`.
    HostSubmit,
    /// The person's Enter on the pane.
    PersonEnter,
    /// The Assistant dispatched a prompt to Pi.
    Assistant,
}

impl TurnSource<'_> {
    fn name(&self) -> &str {
        match self {
            Self::Hook(event) => event,
            Self::HostSubmit => "host_submit",
            Self::PersonEnter => "person_enter",
            Self::Assistant => "assistant",
        }
    }
}

/// The open record that says terminal `t`'s agent is waiting on the person.
fn open_human_record<'a>(
    t: &crate::host::pane::TerminalPane,
    pane_id: u64,
    needs_you: &'a [crate::broker::gate::NeedsYouRecord],
) -> Option<&'a crate::broker::gate::NeedsYouRecord> {
    let pane_actor = format!("pane:{pane_id}");
    needs_you.iter().find(|n| {
        n.kind != crate::broker::gate::NeedsYouKind::AgentDone
            && match &n.actor {
                crate::broker::principal::RecordOwner::Pane(owner) => {
                    t.authority().is_some_and(|live| live.principal() == *owner)
                }
                crate::broker::principal::RecordOwner::Legacy(_) => false,
                _ => {
                    n.details.as_ref().and_then(|d| d.pane_id) == Some(pane_id)
                        || n.resource == pane_actor
                        || n.run_tag.as_deref() == Some(pane_actor.as_str())
                        || n.run_tag
                            .as_ref()
                            .zip(t.agent_session_id.as_ref())
                            .is_some_and(|(a, b)| a == b)
                }
            }
    })
}

impl PlexiApp {
    /// Keep each pane's wait in step with the open records. Runs each frame
    /// and before each request, the two places a pane's state is read.
    pub(crate) fn sync_person_waits(&mut self) {
        use crate::broker::gate::NeedsYouKind;
        let needs_you = crate::app::attention_queue::open_needs_you_items();
        let mut changed = false;
        for win in &mut self.windows {
            for (&pane_id, pane) in win.panes.iter_mut() {
                let Some(t) = pane.terminal_incarnation_mut() else {
                    continue;
                };
                let wait = open_human_record(t, pane_id, &needs_you).map(|record| {
                    crate::host::pane::PersonWait {
                        // An approval's text is its requester's to read.
                        detail: matches!(
                            record.kind,
                            NeedsYouKind::Question | NeedsYouKind::BlockedRun
                        )
                        .then(|| record.summary.clone()),
                    }
                });
                if t.waiting_on_person != wait {
                    log::info!(
                        "agents: pane_id={pane_id} waiting on the person={}",
                        wait.is_some()
                    );
                    t.waiting_on_person = wait;
                    changed = true;
                }
            }
        }
        if changed {
            self.refresh_portal_context_states();
            self.ctx.request_repaint();
        }
    }

    /// Whether a question from `pane_id` goes to the agent in its parent pane.
    /// That pane must be live and running an agent: no other pane is woken,
    /// and who spawned a pane does not say who will answer it.
    pub(crate) fn asks_parent_agent(&self, pane_id: u64) -> bool {
        self.live_agent_parent(pane_id).is_some()
    }

    /// The live parent agent that hears `pane_id`'s questions, results and
    /// state, so the person's queue does not (stint 2205). A closed child is
    /// matched to the parent its result was recorded for.
    pub(crate) fn live_agent_parent(&self, pane_id: u64) -> Option<u64> {
        match self.terminal_incarnation(pane_id) {
            Some(t) => t.parent_pane_id,
            None => self.child_parent_panes.get(&pane_id).copied(),
        }
        .filter(|&parent| {
            self.terminal_incarnation(parent).is_some_and(|parent| {
                !parent.exited
                    && !parent.is_standby()
                    && (parent.agent_launch.is_some()
                        || parent.observed_agent.is_some()
                        || parent.agent.as_ref().is_some_and(|agent| {
                            !matches!(
                                agent.state,
                                AgentState::Interrupted
                                    | AgentState::Failed
                                    | AgentState::ExitedUnreported
                            )
                        }))
            })
        })
    }

    /// Record what a hook report says about the pane's open permission
    /// prompts. True when the report must not change the pane's state: a
    /// prompt is still open, or a subagent spoke for a completed agent.
    ///
    /// Claude's PermissionRequest names no tool use id, so a prompt is matched
    /// by agent, tool and input, and otherwise ends with its batch or turn
    /// (https://code.claude.com/docs/en/hooks).
    pub(crate) fn hold_report(
        &mut self,
        pane_id: u64,
        agent: &str,
        state: &AgentState,
        event: Option<&str>,
        hook: Option<&plexi_protocol::AgentHookCall>,
    ) -> bool {
        if agent != "claude-code" {
            return false;
        }
        let Some(t) = self
            .windows
            .iter_mut()
            .find_map(|w| w.panes.get_mut(&pane_id)?.terminal_incarnation_mut())
        else {
            return false;
        };
        let agent_id = hook.and_then(|hook| hook.agent_id.clone());
        let call = hook.and_then(|hook| hook.call.clone());
        if matches!(event, Some("PermissionRequest" | "SubagentStop")) {
            log::info!("agents: pane_id={pane_id} event={event:?} agent_id={agent_id:?}");
        }
        if event == Some("PermissionRequest") {
            if let Some(call) = call {
                t.open_prompts.push(crate::host::pane::OpenPrompt {
                    agent_id,
                    call,
                    detail: None,
                    needs_you_id: None,
                });
            }
            return false;
        }
        if matches!(
            state,
            AgentState::Blocked | AgentState::NeedsYou | AgentState::Completed
        ) {
            return false;
        }
        let before = t.open_prompts.len();
        match event {
            Some("PostToolUse") => {
                if let Some(index) = t
                    .open_prompts
                    .iter()
                    .position(|p| p.agent_id == agent_id && Some(&p.call) == call.as_ref())
                {
                    t.open_prompts.remove(index);
                }
            }
            Some("PreToolUse") => {}
            Some("SessionEnd") | None => t.open_prompts.clear(),
            // Claude takes no typed prompt while a permission dialog has
            // focus: the main agent's next prompt means no dialog is on
            // screen, whichever agent filed it (a stopped subagent sends no
            // SubagentStop of its own).
            Some("UserPromptSubmit") if agent_id.is_none() => t.open_prompts.clear(),
            Some(_) => t.open_prompts.retain(|p| p.agent_id != agent_id),
        }
        let ended = before - t.open_prompts.len();
        let held = !t.open_prompts.is_empty()
            || (agent_id.is_some() && t.completion_stands())
            || (event == Some("SubagentStop") && ended == 0);
        if held || ended > 0 {
            log::info!(
                "agents: pane_id={pane_id} event={event:?} subagent={} prompts_ended={ended} prompts_open={} held={held}",
                agent_id.is_some(),
                t.open_prompts.len()
            );
        }
        held
    }

    /// Bind the row a permission prompt filed to that prompt.
    pub(crate) fn note_prompt_row(
        &mut self,
        pane_id: u64,
        event: Option<&str>,
        filed: Option<String>,
    ) {
        if event != Some("PermissionRequest") {
            return;
        }
        if let Some(prompt) = self
            .windows
            .iter_mut()
            .find_map(|w| w.panes.get_mut(&pane_id)?.terminal_incarnation_mut())
            .and_then(|t| t.open_prompts.last_mut())
        {
            prompt.needs_you_id = filed;
        }
    }

    /// The harness exited: nothing it asked is on screen.
    pub(crate) fn forget_prompts(&mut self, pane_id: u64) {
        if let Some(t) = self
            .windows
            .iter_mut()
            .find_map(|w| w.panes.get_mut(&pane_id)?.terminal_incarnation_mut())
        {
            t.open_prompts.clear();
        }
    }

    /// A prompt reached the agent: the one turn boundary for every source
    /// (stint 2094). Opens the next result turn once the current one has
    /// committed; the pane's last completion now describes earlier work, and
    /// its result stays readable.
    pub(crate) fn begin_agent_turn(&mut self, pane_id: u64, source: TurnSource<'_>) {
        if let Some(results) = self.pane_results.get_mut(&pane_id) {
            if results.begin_turn() {
                let turn = results.latest().map_or(0, |(turn, _)| turn) + 1;
                log::info!(
                    "pane_result: turn opened pane_id={pane_id} turn={turn} source={}",
                    source.name()
                );
                let mut provenance = self.pane_observation_provenance(pane_id);
                if let TurnSource::Hook(event) = source {
                    provenance.source = crate::host::pane_lifecycle::Source::Hook;
                    provenance.raw_event = Some(event.to_string());
                }
                self.emit_pane_lifecycle(
                    pane_id,
                    crate::host::pane_lifecycle::PaneLifecycleEvent::TurnStarted {
                        turn,
                        provenance,
                    },
                );
            }
        }
        let Some(t) = self
            .windows
            .iter_mut()
            .find_map(|w| w.panes.get_mut(&pane_id)?.as_terminal_mut())
        else {
            return;
        };
        if t.completion_stands() {
            log::info!("agents: new turn ends completion pane_id={pane_id}");
        }
        t.agent_completed = false;
        t.turn_since_completed = true;
    }

    /// A PTY prompt source (host submit, the person's Enter) starts a turn
    /// only on an agent pane that is not waiting on the person: an Enter that
    /// answers a permission dialog resumes the current turn.
    pub(crate) fn begin_agent_turn_from_input(&mut self, pane_id: u64, source: TurnSource<'_>) {
        // The reported state, not the shown one: a standing completion masks a
        // later report that the agent waits.
        let prompts_agent = self
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane_id))
            .and_then(|pane| Some((pane.agent()?, pane.as_terminal()?)))
            .is_some_and(|(agent, t)| {
                !t.waits() && !matches!(agent.state, AgentState::Blocked | AgentState::NeedsYou)
            });
        if prompts_agent {
            self.begin_agent_turn(pane_id, source);
        }
    }

    pub(crate) fn fleet_focused_pane(&self) -> Option<u64> {
        let win = self.windows.get(self.active_window)?;
        Self::find_pane_in_tile(&win.tree, win.focused_pane?)
    }

    pub(crate) fn record_agent_interaction(&mut self, pane_id: u64, kind: &str) {
        let Some(terminal) = self
            .windows
            .iter_mut()
            .find_map(|window| window.panes.get_mut(&pane_id)?.as_terminal_mut())
        else {
            return;
        };
        let now = crate::platform::clock::now_millis() as u64;
        if terminal.last_interaction_at != now {
            terminal.last_interaction_at = now;
            if terminal.is_agent_pane() {
                log::info!("agents: interaction pane={pane_id} kind={kind}");
                self.mark_workspace_dirty();
            }
        }
    }

    pub(crate) fn mark_agent_seen(&mut self, pane_id: u64) {
        let mut changed = false;
        for win in &mut self.windows {
            if let Some(t) = win
                .panes
                .get_mut(&pane_id)
                .and_then(|p| p.as_terminal_mut())
            {
                t.program_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .mark_seen();
                if !t.fleet_seen && (t.fleet_done_unseen || t.agent_completed) {
                    t.fleet_seen = true;
                    changed = true;
                }
            }
        }
        for record in self
            .fleet_history
            .borrow_mut()
            .iter_mut()
            .filter(|r| r.pane_id == pane_id && !r.fleet_seen)
        {
            record.fleet_seen = true;
            if let Err(e) = crate::workspace::append_agent_history(record) {
                log::error!(
                    "agents: persist archived seen run_id={}: {e}",
                    record.run_id
                );
                record.fleet_seen = false;
            }
        }
        if changed {
            log::info!("agents: seen pane_id={pane_id}");
            self.mark_workspace_dirty();
        }
    }

    pub(crate) fn dismiss_fleet_agent(
        &mut self,
        target: Option<u64>,
        all_failed: bool,
    ) -> Vec<u64> {
        let now = crate::platform::clock::now_secs();
        let stalled_after = self
            .config
            .agents
            .as_ref()
            .and_then(|a| a.stalled_after_secs)
            .unwrap_or(120);
        let mut dismissed_ids = Vec::new();
        for win in &mut self.windows {
            for (&pane_id, pane) in win.panes.iter_mut() {
                let Some(t) = pane.as_terminal_mut() else {
                    continue;
                };
                if !t.is_agent_pane() {
                    continue;
                }
                let (state, _) = t.effective_agent_state();
                let is_stalled_idle = state == AgentState::Idle
                    && t.ephemeral
                    && !t.fleet_done_unseen
                    && now.saturating_sub(t.fleet_since) > stalled_after;
                let is_failure = matches!(
                    state,
                    AgentState::Failed | AgentState::Interrupted | AgentState::ExitedUnreported
                ) || is_stalled_idle;
                let should_dismiss = match (target, all_failed) {
                    (Some(id), _) => pane_id == id,
                    (None, true) => is_failure && !t.fleet_dismissed,
                    (None, false) => false,
                };
                if should_dismiss {
                    t.fleet_dismissed = true;
                    t.fleet_seen = true;
                    if let Some(ref mut s) = t.standby_session {
                        s.fleet_dismissed = true;
                        s.fleet_seen = true;
                    }
                    if !dismissed_ids.contains(&pane_id) {
                        dismissed_ids.push(pane_id);
                    }
                }
            }
        }
        for record in self.fleet_history.borrow_mut().iter_mut() {
            let is_failure = matches!(
                record.last_state,
                AgentState::Failed | AgentState::Interrupted | AgentState::ExitedUnreported
            );
            let should_dismiss = match (target, all_failed) {
                (Some(id), _) => {
                    record.pane_id == id && (!record.fleet_dismissed || !record.fleet_seen)
                }
                (None, true) => is_failure && !record.fleet_dismissed,
                (None, false) => false,
            };
            if should_dismiss {
                record.fleet_dismissed = true;
                record.fleet_seen = true;
                if let Err(e) = crate::workspace::append_agent_history(record) {
                    log::error!(
                        "agents: persist archived dismiss run_id={}: {e}",
                        record.run_id
                    );
                }
                if !dismissed_ids.contains(&record.pane_id) {
                    dismissed_ids.push(record.pane_id);
                }
            }
        }
        if !dismissed_ids.is_empty() {
            log::info!(
                "agents: dismissed fleet run(s) target={target:?} all_failed={all_failed} ids={dismissed_ids:?}"
            );
            self.mark_workspace_dirty();
        }
        dismissed_ids
    }

    pub(crate) fn agent_inputs(&self) -> Vec<AgentInput> {
        let needs_you =
            crate::broker::gate::PermissionMonitor::loaded(&crate::config::config_dir())
                .map(|m| m.host_records().open())
                .unwrap_or_default();
        self.agent_inputs_with_needs_you(&needs_you, true)
    }

    pub(crate) fn agent_inputs_with_needs_you(
        &self,
        needs_you: &[crate::broker::gate::NeedsYouRecord],
        include_history_and_tails: bool,
    ) -> Vec<AgentInput> {
        let mut input = Vec::new();
        for win in &self.windows {
            let context_name = self
                .router
                .iter()
                .find(|c| c.context_id == win.context_id)
                .map(|c| c.name.displayed().to_string())
                .unwrap_or_default();
            for (&pane_id, pane) in win.panes.iter() {
                let Some(t) = pane.as_terminal() else {
                    continue;
                };
                if !t.is_agent_pane() {
                    continue;
                }
                let report = pane.agent();
                let (state, effective_detail) = t.effective_agent_state();
                let question = report
                    .and_then(|a| a.detail.clone())
                    .filter(|s| !s.is_empty());
                let human_record = open_human_record(t, pane_id, needs_you);
                // The caller's records may be newer than the pane's last sync.
                let state = if human_record.is_some() && !t.exited {
                    AgentState::NeedsYou
                } else {
                    state
                };
                let blocked_on = if let Some(n) = human_record {
                    if matches!(
                        n.kind,
                        crate::broker::gate::NeedsYouKind::ApprovalClick
                            | crate::broker::gate::NeedsYouKind::PermissionChange
                            | crate::broker::gate::NeedsYouKind::PolicyChange
                            | crate::broker::gate::NeedsYouKind::PermissionRequest
                    ) {
                        Some(BlockedOn::Permission {
                            summary: n.summary.clone(),
                        })
                    } else {
                        Some(BlockedOn::Human {
                            question: n.summary.clone(),
                        })
                    }
                } else if t.last_blocked_reason == Some(AgentBlockedReason::PermissionPrompt) {
                    Some(BlockedOn::Permission {
                        summary: question
                            .clone()
                            .unwrap_or_else(|| "Permission requested".into()),
                    })
                } else if matches!(state, AgentState::Blocked | AgentState::NeedsYou) {
                    question
                        .map(|question| match t.parent_pane_id {
                            Some(parent) if state != AgentState::NeedsYou => BlockedOn::Agent {
                                pane_id: parent,
                                role: self
                                    .windows
                                    .iter()
                                    .find_map(|w| w.panes.get(&parent))
                                    .and_then(|p| p.as_terminal())
                                    .and_then(|t| t.agent_role.clone())
                                    .unwrap_or_else(|| "parent".into()),
                                question,
                            },
                            _ => BlockedOn::Human { question },
                        })
                        .or_else(|| {
                            self.pane_mailboxes
                                .get(&pane_id)
                                .and_then(|q| q.front())
                                .and_then(|m| m.from_pane_id)
                                .map(|from_pane| BlockedOn::Message { from_pane })
                        })
                } else {
                    None
                };
                let events = self
                    .pending_notifications
                    .iter()
                    .filter(|n| n.agent_source_pane() == pane_id && (!n.notify_id.starts_with("agent-attention-") ||
                        t.authority().is_some_and(|authority| n.notify_id == super::notifications::PendingNotification::agent_attention_id(&authority.principal()))))
                    .map(|n| n.agent_event())
                    .collect();
                let parent_title = t.parent_pane_id.and_then(|parent_id| {
                    self.windows
                        .iter()
                        .find_map(|w| w.panes.get(&parent_id))
                        .and_then(|p| p.as_terminal())
                        .and_then(|pt| {
                            crate::agent::fleet::clean_human_title(
                                pt.agent_role
                                    .as_deref()
                                    .or(pt.name.as_deref())
                                    .or(pt.agent_harness.as_deref())
                                    .unwrap_or(""),
                            )
                        })
                });
                let failure_detail =
                    effective_detail
                        .clone()
                        .filter(|s| !s.is_empty())
                        .or_else(|| match t.exit_status {
                            Some(crate::host::pane_lifecycle::ExitStatus::Code(0))
                                if state == AgentState::ExitedUnreported =>
                            {
                                Some("exited (0) without calling plexi agent done".into())
                            }
                            _ => None,
                        });
                let raw_harness = t
                    .agent_harness
                    .clone()
                    .or_else(|| report.map(|a| a.agent.clone()))
                    .unwrap_or_else(|| "unknown".into());
                let role = crate::agent::fleet::resolve_agent_label(
                    t.agent_role.as_deref(),
                    Some(&raw_harness),
                    t.name.as_deref(),
                );
                let harness = crate::agent::fleet::resolve_harness_label(
                    Some(&raw_harness),
                    t.agent_role.as_deref(),
                );
                input.push(AgentInput {
                    live: true,
                    pane_id,
                    parent_pane_id: t.parent_pane_id,
                    spawned_by: t.spawned_by.clone(),
                    pending_child_results_count: t.pending_child_results.len(),
                    role,
                    harness,
                    pane_name: t.name.clone(),
                    definition_id: t.agent_role.clone(),
                    ask_id: human_record.map(|record| record.id.clone()),
                    last_interaction_at: t.last_interaction_at,
                    parent_title,
                    context_name: context_name.clone(),
                    state: state.clone(),
                    since: t.fleet_since,
                    ephemeral: t.ephemeral,
                    seen: t.fleet_seen,
                    dismissed: t.fleet_dismissed,
                    previous_session: t.standby_session.is_some(),
                    done_unseen: t.fleet_done_unseen,
                    blocked_on,
                    failure_detail,
                    tail: if !include_history_and_tails {
                        None
                    } else if matches!(state, AgentState::Failed | AgentState::ExitedUnreported) {
                        effective_detail.map(|reason| {
                            format!(
                                "{}: {reason}",
                                if state == AgentState::Failed {
                                    "failed"
                                } else {
                                    "exited without report"
                                }
                            )
                        })
                    } else {
                        t.capture_tail_preview()
                    },
                    result_unvalidated: self
                        .pane_results
                        .get(&pane_id)
                        .is_some_and(|r| r.committed.is_none() && r.unvalidated.is_some()),
                    result: self
                        .pane_results
                        .get(&pane_id)
                        .and_then(|r| r.committed.clone().or_else(|| r.unvalidated.clone()))
                        .or_else(|| t.fleet_result.clone()),
                    events,
                });
            }
        }
        if !include_history_and_tails {
            return input;
        }
        let live_ids: std::collections::HashSet<_> = input.iter().map(|r| r.pane_id).collect();
        for record in self.fleet_history.borrow().iter().rev().take(50) {
            if live_ids.contains(&record.pane_id) {
                continue;
            }
            let role = crate::agent::fleet::resolve_agent_label(
                record.config_name.as_deref(),
                Some(&record.harness),
                record.pane_name.as_deref(),
            );
            let harness = crate::agent::fleet::resolve_harness_label(
                Some(&record.harness),
                record.config_name.as_deref(),
            );
            input.push(AgentInput {
                live: false,
                pane_id: record.pane_id,
                parent_pane_id: record.parent_pane_id,
                spawned_by: record.spawned_by.clone(),
                pending_child_results_count: 0,
                role,
                harness,
                pane_name: record.pane_name.clone(),
                definition_id: record.config_name.clone(),
                ask_id: None,
                last_interaction_at: 0,
                parent_title: None,
                context_name: record.context_name.clone(),
                state: record.last_state.clone(),
                since: record.closed_at,
                ephemeral: false,
                seen: record.fleet_seen,
                dismissed: record.fleet_dismissed,
                previous_session: true,
                done_unseen: record.last_state == AgentState::Completed && !record.fleet_seen,
                blocked_on: None,
                failure_detail: record
                    .last_detail
                    .clone()
                    .or_else(|| record.summary.clone()),
                tail: record.tail_preview.clone(),
                result: record.result.clone(),
                result_unvalidated: false,
                events: vec![],
            });
        }
        input
    }

    pub(crate) fn agents_view(&self, filter: FleetFilter) -> AgentsView {
        let stale_failure_hours = self
            .config
            .agents
            .as_ref()
            .and_then(|a| a.stale_failure_hours)
            .unwrap_or(crate::agent::fleet::DEFAULT_STALE_FAILURE_HOURS);
        AgentsView::build_with_stale_hours(
            self.agent_inputs()
                .into_iter()
                .filter(|agent| {
                    agent.live
                        || matches!(
                            agent.state,
                            AgentState::Failed
                                | AgentState::Interrupted
                                | AgentState::ExitedUnreported
                        )
                })
                .collect(),
            crate::platform::clock::now_secs(),
            self.config
                .agents
                .as_ref()
                .and_then(|a| a.stalled_after_secs)
                .unwrap_or(120),
            stale_failure_hours,
            self.fleet_focused_pane(),
            filter,
        )
    }

    /// Stint 2198: store each pane's live-descendant roll-up, the one
    /// derivation every surface reads. With `agent_children` off none is set.
    pub(crate) fn refresh_agent_rollups(&mut self) {
        let live: Vec<_> = if crate::release::feature_enabled(
            crate::release::ReleaseFeature::AgentChildren,
        ) {
            self.windows
                .iter()
                .flat_map(|w| w.panes.iter())
                .filter_map(|(&id, pane)| {
                    let t = pane.as_terminal().filter(|t| !t.exited)?;
                    Some((id, t.parent_pane_id, pane.effective_agent()?.state))
                })
                .collect()
        } else {
            Vec::new()
        };
        let rollups = crate::agent::fleet::child_rollups(&live);
        for (&id, pane) in self.windows.iter_mut().flat_map(|w| w.panes.iter_mut()) {
            let Some(t) = pane.as_terminal_mut() else { continue };
            let next = rollups.get(&id).cloned();
            if t.child_rollup != next {
                log::info!(
                    "agent_rollup: pane={id} {:?} -> {:?}",
                    t.child_rollup, next
                );
                t.child_rollup = next;
            }
        }
        // Stint 2199: each parent's header pips read the same derivation, the
        // child's shown state, so a pip and its tab nub never disagree.
        let mut pips: std::collections::BTreeMap<u64, Vec<crate::ui::pane_header::ChildPip>> =
            Default::default();
        for (id, parent, _) in &live {
            let (Some(parent), Some(pane)) = (parent, self.windows.iter().find_map(|w| w.panes.get(id))) else {
                continue;
            };
            let (Some(state), Some(t)) = (pane.effective_activity(), pane.as_terminal()) else {
                continue;
            };
            let name = t.name.clone().unwrap_or_else(|| format!("pane {id}"));
            let peek = match t.capture_peek() {
                Some(tail) => format!("{name} · {}\n{tail}", state.as_str()),
                None => format!("{name} · {}", state.as_str()),
            };
            pips.entry(*parent).or_default().push(crate::ui::pane_header::ChildPip {
                pane_id: *id,
                state: state.clone(),
                peek,
            });
        }
        for (&id, pane) in self.windows.iter_mut().flat_map(|w| w.panes.iter_mut()) {
            let Some(t) = pane.as_terminal_mut() else { continue };
            let mut next = pips.remove(&id).unwrap_or_default();
            // Spawn order: pane ids are allocated monotonically.
            next.sort_by_key(|pip| pip.pane_id);
            if t.child_pips.len() != next.len() {
                log::info!("agent_children: pane={id} header pips {} -> {}", t.child_pips.len(), next.len());
            }
            t.child_pips = next;
        }
    }

    /// Runs from logic, including hidden windows and inactive contexts.
    pub(crate) fn sync_agents_panes(&mut self, ctx: &egui::Context) {
        self.refresh_agent_rollups();
        if let Some(next_stall) = self.notify_parents_of_child_states() {
            ctx.request_repaint_after(next_stall);
        }
        self.service_agent_attention(ctx);
        if let Some(id) = self.fleet_focused_pane() {
            self.mark_agent_seen(id);
        }
        let has_agents_pane = self.windows.iter().flat_map(|w| w.panes.values()).any(
            |p| matches!(p, crate::host::pane::Pane::View(a) if a.runtime.type_id() == "agents"),
        );
        if !has_agents_pane {
            return;
        }
        let view = self.agents_view(FleetFilter::All);
        for win in &mut self.windows {
            for pane in win.panes.values_mut() {
                if let crate::host::pane::Pane::View(a) = pane {
                    if let crate::host::pane::ViewRuntime::Builtin(app) = &mut a.runtime {
                        app.sync_agents_view(&view);
                    }
                }
            }
        }
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }

    pub(crate) fn reply_to_fleet_agent(&mut self, pane_id: u64, from_pane_id: u64, text: String) {
        let Some((index, _)) = self.find_pane_in_any_window(pane_id) else {
            log::warn!("agents: reply target {pane_id} no longer exists");
            return;
        };
        self.enqueue_pane_message(
            pane_id,
            Some(from_pane_id),
            serde_json::json!({"answer":text}).to_string(),
        );
        self.resume_agent_state(index, pane_id);
        self.withdraw_agent_attention_items(pane_id, crate::broker::gate::AgentQuestionEnd::Reply);
        self.mark_workspace_dirty();
        log::info!("agents: reply delivered pane_id={pane_id} from_pane_id={from_pane_id}");
    }

    fn resume_agent_state(&mut self, index: usize, pane_id: u64) {
        if let Some(pane) = self.windows[index].panes.get_mut(&pane_id) {
            if let Some(mut state) = pane.agent().cloned() {
                state.state = AgentState::Working;
                state.detail = None;
                pane.set_agent(Some(state));
            }
            if let Some(t) = pane.as_terminal_mut() {
                t.last_blocked_reason = None;
            }
        }
    }

    /// The person cleared a question with nothing to pick. Its agent, if it
    /// is still the one that asked, is told through its mailbox.
    pub(crate) fn dismiss_typed_question(&mut self, id: &str) -> Result<(), String> {
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .map_err(|error| error.to_string())?;
        let row = monitor
            .host_records()
            .question(id)
            .filter(|row| row.is_typed_question())
            .ok_or_else(|| format!("{id} is not a question without choices"))?;
        self.refuse_from_desktop(id, "question dismiss")?;
        let live = row
            .actor
            .pane()
            .filter(|owner| self.pane_principal(owner.number()).as_ref() == Some(*owner))
            .map(|owner| owner.number());
        let Some(pane_id) = live else {
            log::info!("attention: dismissed {id}; its agent is gone");
            return Ok(());
        };
        self.enqueue_pane_message(
            pane_id,
            None,
            serde_json::json!({
                "status": "dismissed", "needs_you_id": id, "question": row.summary,
            })
            .to_string(),
        );
        if let Some((index, _)) = self.find_pane_in_any_window(pane_id) {
            let waiting_on_it = self.windows[index].panes[&pane_id].agent().is_some_and(|a| {
                matches!(a.state, AgentState::NeedsYou | AgentState::Blocked)
                    && a.detail.as_deref() == Some(row.summary.as_str())
            });
            if waiting_on_it {
                self.resume_agent_state(index, pane_id);
                self.mark_workspace_dirty();
            }
        }
        if let Some(owner) = row.actor.pane() {
            self.clear_agent_attention_notification(owner);
        }
        log::info!("attention: dismissed {id}; told pane_id={pane_id}");
        Ok(())
    }

    pub(crate) fn open_agents_pane(&mut self) {
        if self.plugin_blocked("agents") {
            return;
        }
        log::info!("agents: open pane");
        if let Err(e) =
            self.launch_view_by_id_with_layout("agents", Some("split_h".into()), &[], None)
        {
            log::error!("agents: open failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::HostHarness;

    #[test]
    fn agents_view_excludes_closed_runs_but_retains_history() {
        let mut h = HostHarness::new();
        let live = h.add_focused_terminal();
        h.app.windows[0]
            .panes
            .get_mut(&live)
            .unwrap()
            .set_agent(Some(plexi_protocol::PaneAgentState {
                pane_id: live,
                state: plexi_protocol::AgentState::Working,
                agent: "pi".into(),
                detail: None,
                session_id: None,
            }));
        for (pane_id, state) in [
            (900001, "working"),
            (900002, "blocked"),
            (900003, "completed"),
        ] {
            let record = serde_json::from_value(serde_json::json!({
                "run_id": format!("old-{pane_id}"), "pane_id": pane_id,
                "context_id": 1, "context_name": "previous session", "harness": "codex",
                "cwd": "/tmp", "last_state": state, "closed_at": 1
            }))
            .unwrap();
            h.app.fleet_history.borrow_mut().push(record);
        }
        let view = h.app.agents_view(plexi_protocol::FleetFilter::All);
        let ids: Vec<_> = view
            .tasks
            .iter()
            .flat_map(|t| &t.rows)
            .map(|r| r.pane_id)
            .collect();
        assert_eq!(ids, vec![live]);
        assert_eq!(h.app.fleet_history.borrow().len(), 3);
    }

    #[test]
    fn dismiss_fleet_agent_removes_from_fleet_and_retains_history() {
        let mut h = HostHarness::new();
        let failed_live = h.add_focused_terminal();
        h.app.windows[0]
            .panes
            .get_mut(&failed_live)
            .unwrap()
            .set_agent(Some(plexi_protocol::PaneAgentState {
                pane_id: failed_live,
                state: plexi_protocol::AgentState::Failed,
                agent: "claude-code".into(),
                detail: Some("exit code 1".into()),
                session_id: None,
            }));
        let record: crate::workspace::AgentHistoryRecord =
            serde_json::from_value(serde_json::json!({
                "run_id": "old-215",
                "pane_id": 215,
                "context_id": 1,
                "context_name": "morning",
                "harness": "twcodex",
                "cwd": "/tmp",
                "last_state": "failed",
                "last_detail": "command not found: twcodex",
                "closed_at": 100
            }))
            .unwrap();
        crate::workspace::append_agent_history(&record).unwrap();
        h.app.fleet_history.borrow_mut().push(record);

        let before = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert_eq!(before.tasks.len(), 1);
        assert_eq!(before.tasks[0].rows[0].pane_id, failed_live);
        assert_eq!(before.tasks[0].rows[0].role, "claude-code");
        assert_eq!(
            before.tasks[0].rows[0].reason.as_deref(),
            Some("exit code 1")
        );
        assert_eq!(before.older.len(), 1);
        assert_eq!(before.older[0].pane_id, 215);

        let dismissed = h.app.dismiss_fleet_agent(None, true);
        assert!(dismissed.contains(&failed_live));
        assert!(dismissed.contains(&215));

        let after = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert!(after.tasks.is_empty());
        assert!(after.older.is_empty());
        let history = crate::workspace::load_agent_history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].pane_id, 215);
        assert!(history[0].fleet_dismissed);
    }

    #[test]
    fn dismiss_all_failed_dismisses_live_pi_exit_failure_before_pane_close() {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        let terminal = h.app.windows[0]
            .panes
            .get_mut(&pane_id)
            .expect("live terminal must exist")
            .as_terminal_mut()
            .expect("focused fixture is a terminal");
        terminal.agent_role = Some("build-runner".into());
        terminal.agent_harness = Some("pi".into());
        terminal.agent = Some(plexi_protocol::PaneAgentState {
            pane_id,
            state: plexi_protocol::AgentState::Working,
            agent: "pi".into(),
            detail: Some("building2".into()),
            session_id: Some("pi-live-exit-3".into()),
        });
        terminal.exited = true;
        terminal.exit_status = Some(crate::host::pane_lifecycle::ExitStatus::Code(3));

        let before = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert_eq!(before.tasks.len(), 1);
        assert_eq!(
            before.tasks[0].rows[0].display_state,
            crate::agent::fleet::DisplayState::Failed
        );
        assert_eq!(
            before.tasks[0].rows[0].reason.as_deref(),
            Some("exited (3)")
        );

        let dismissed = h.app.dismiss_fleet_agent(None, true);
        assert_eq!(dismissed, vec![pane_id]);
        let terminal = h.app.windows[0]
            .panes
            .get(&pane_id)
            .expect("live terminal must not be closed by dismissal")
            .as_terminal()
            .expect("focused fixture is a terminal");
        assert!(terminal.fleet_dismissed);
        assert!(terminal.fleet_seen);
        assert!(h
            .app
            .agents_view(plexi_protocol::FleetFilter::All)
            .tasks
            .is_empty());
    }

    #[test]
    fn pi_agent_lifecycle_transitions_through_working_waiting_done_failed_in_fleet() {
        let mut h = HostHarness::new();
        let pi_pane = h.add_focused_terminal();
        {
            let t = h.app.windows[0]
                .panes
                .get_mut(&pi_pane)
                .unwrap()
                .as_terminal_mut()
                .unwrap();
            t.agent_role = Some("reviewer".into());
            t.agent_harness = Some("pi".into());
            t.name = Some("review-bot".into());
        }
        let other_pane = h
            .app
            .split_focused(true, None, false, false, None)
            .expect("second terminal");
        h.run_frames(3);
        h.focus_pane(other_pane);

        assert_eq!(h.app.fleet_focused_pane(), Some(other_pane));

        // 1. Working: Pi starts a turn
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id: pi_pane,
            state: plexi_protocol::AgentState::Working,
            agent: "pi".into(),
            detail: Some("analyzing diff".into()),
            session_id: Some("pi-sess-1".into()),
            event: Some("agent_start".into()),
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();

        let view_working = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert_eq!(view_working.tasks.len(), 1);
        let row_working = &view_working.tasks[0].rows[0];
        assert_eq!(row_working.role, "reviewer");
        assert_eq!(row_working.harness, "pi");
        assert_eq!(
            row_working.display_state,
            crate::agent::fleet::DisplayState::Working
        );
        assert_eq!(view_working.tasks[0].title, "reviewer · Test");

        // 2. Waiting (Blocked on question): Pi asks user for input
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id: pi_pane,
            state: plexi_protocol::AgentState::Blocked,
            agent: "pi".into(),
            detail: Some("Which branch to compare?".into()),
            session_id: Some("pi-sess-1".into()),
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();

        let view_waiting = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert_eq!(view_waiting.tasks.len(), 1);
        let row_waiting = &view_waiting.tasks[0].rows[0];
        assert_eq!(
            row_waiting.display_state,
            crate::agent::fleet::DisplayState::Blocked
        );
        assert!(row_waiting.needs_you);
        assert_eq!(
            row_waiting.blocked_on.as_ref().map(|b| b.label()),
            Some("Waiting for you: Which branch to compare?".into())
        );
        assert_eq!(
            row_waiting.next_hint.as_deref(),
            Some(format!("plexi pane focus {pi_pane}").as_str())
        );
        assert_eq!(h.app.next_blocked_agent(), Some(pi_pane));

        // 3. Settling to Idle: Pi turn finishes
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id: pi_pane,
            state: plexi_protocol::AgentState::Idle,
            agent: "pi".into(),
            detail: None,
            session_id: Some("pi-sess-1".into()),
            event: Some("agent_end".into()),
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();

        let view_idle = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert_eq!(view_idle.tasks.len(), 1);
        let row_idle = &view_idle.tasks[0].rows[0];
        assert_eq!(
            row_idle.display_state,
            crate::agent::fleet::DisplayState::Idle
        );
        assert_eq!(row_idle.blocked_on, None);

        // 4. Failed: Pi reports failure
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id: pi_pane,
            state: plexi_protocol::AgentState::Failed,
            agent: "pi".into(),
            detail: Some("permission denied reading /private/key".into()),
            session_id: Some("pi-sess-1".into()),
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();

        let view_failed = h.app.agents_view(plexi_protocol::FleetFilter::All);
        let row_failed = &view_failed.tasks[0].rows[0];
        assert_eq!(
            row_failed.display_state,
            crate::agent::fleet::DisplayState::Failed
        );
        assert_eq!(
            row_failed.reason.as_deref(),
            Some("permission denied (permission denied reading /private/key)")
        );
        assert!(row_failed
            .next_hint
            .as_deref()
            .unwrap()
            .contains(&format!("plexi agent fleet dismiss {pi_pane}")));

        assert!(h.app.pane_navigate(other_pane));
        assert_eq!(h.app.fleet_focused_pane(), Some(other_pane));
        // 5. Done (Completed): Pi completes
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id: pi_pane,
            state: plexi_protocol::AgentState::Completed,
            agent: "pi".into(),
            detail: Some("Review finished".into()),
            session_id: Some("pi-sess-1".into()),
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();

        assert_eq!(h.app.fleet_focused_pane(), Some(other_pane));
        let terminal = h.app.windows[0]
            .panes
            .get(&pi_pane)
            .unwrap()
            .as_terminal()
            .unwrap();
        assert!(!terminal.fleet_seen, "agent should remain unseen");
        assert_eq!(
            terminal.effective_agent_state().0,
            plexi_protocol::AgentState::Completed
        );
        let view_done = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert_eq!(
            view_done.tasks[0].rows[0].display_state,
            crate::agent::fleet::DisplayState::DoneUnseen
        );

        // Mark pane seen -> Idle
        h.app.mark_agent_seen(pi_pane);
        let view_seen = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert_eq!(
            view_seen.tasks[0].rows[0].display_state,
            crate::agent::fleet::DisplayState::Idle
        );
        assert!(view_seen.tasks[0].rows[0].seen);
    }

    #[test]
    fn pi_agent_exited_failure_preserves_failed_state_in_fleet_and_history_across_close_and_dismiss(
    ) {
        let mut h = HostHarness::new();
        let pi_pane = h.add_focused_terminal();
        {
            let t = h.app.windows[0]
                .panes
                .get_mut(&pi_pane)
                .unwrap()
                .as_terminal_mut()
                .unwrap();
            t.agent_role = Some("build-runner".into());
            t.agent_harness = Some("pi".into());
            t.exited = true;
            t.exit_status = Some(crate::host::pane_lifecycle::ExitStatus::Code(3));
            t.agent = Some(plexi_protocol::PaneAgentState {
                pane_id: pi_pane,
                state: plexi_protocol::AgentState::Working,
                agent: "pi".into(),
                detail: Some("building2".into()),
                session_id: Some("pi-exit-3".into()),
            });
            t.observed_agent = None;
        }

        // Live pane with failure exit status reflects Failed in fleet view
        let view_live = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert_eq!(view_live.tasks.len(), 1);
        let row = &view_live.tasks[0].rows[0];
        assert_eq!(row.role, "build-runner");
        assert_eq!(row.harness, "pi");
        assert_eq!(row.display_state, crate::agent::fleet::DisplayState::Failed);
        assert_eq!(row.reason.as_deref(), Some("exited (3)"));

        // Close pane: record_closed_agent_pane archives it into history
        let win_path = h.app.windows[0].path.clone();
        let pane = h.app.windows[0].take_pane(pi_pane).unwrap();
        h.app.record_closed_agent_pane(1, &win_path, &pane);

        // Once closed, failure moves into older view
        let view_closed = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert!(view_closed.tasks.is_empty());
        assert_eq!(view_closed.older.len(), 1);
        assert_eq!(view_closed.older[0].pane_id, pi_pane);
        assert_eq!(view_closed.older[0].role, "build-runner");
        assert_eq!(view_closed.older[0].reason.as_deref(), Some("exited (3)"));

        // Dismissal removes from older while preserving in history
        let dismissed = h.app.dismiss_fleet_agent(Some(pi_pane), false);
        assert_eq!(dismissed, vec![pi_pane]);

        let view_dismissed = h.app.agents_view(plexi_protocol::FleetFilter::All);
        assert!(view_dismissed.older.is_empty());
        let hist = crate::workspace::load_agent_history();
        let rec = hist
            .iter()
            .find(|r| r.pane_id == pi_pane)
            .expect("archived record");
        assert_eq!(rec.last_state, plexi_protocol::AgentState::Failed);
        assert!(rec.fleet_dismissed);
    }

    #[test]
    fn attention_reload_projects_config_without_restart_on_hidden_frame() {
        let mut h = HostHarness::new();
        let path = crate::config::config_path();
        std::fs::write(
            &path,
            "[attention]\nstyle='loud'\nintensity=0.5\ndock='none'\n[theme]\nstate_preset='mono'\n",
        )
        .unwrap();
        h.app.reload_config();
        h.hidden_frame();
        let visual = crate::ui::activity::attention(&h.app.ctx);
        assert!(visual.loud);
        assert!(visual.alpha <= 0.5);
        assert_eq!(h.app.colors.state_working, h.app.colors.state_waiting);
        std::fs::write(&path, "[attention]\nstyle='off'\n").unwrap();
        h.app.reload_config();
        h.hidden_frame();
        assert_eq!(crate::ui::activity::attention(&h.app.ctx).alpha, 0.0);
        assert!(!crate::ui::activity::attention(&h.app.ctx).animate);
    }

    #[test]
    fn fleet_notifications_share_queue_and_suppress_focused_agents() {
        let mut h = HostHarness::new();
        h.app.notifications_enabled = true;
        let agent = h.add_focused_terminal();
        h.app.windows[0]
            .panes
            .get_mut(&agent)
            .unwrap()
            .set_agent(Some(plexi_protocol::PaneAgentState {
                pane_id: agent,
                state: plexi_protocol::AgentState::Blocked,
                agent: "pi".into(),
                detail: Some("Need a branch".into()),
                session_id: None,
            }));
        let notification = crate::app::notifications::PendingNotification {
            sender_pane_id: agent,
            title: "Blocked".into(),
            body: "Need a branch".into(),
            ..Default::default()
        };
        assert!(!h.app.enqueue_notification(
            crate::app::notifications::NotifySource::HostInternal,
            notification.clone()
        ));
        let other = h.add_test_pane();
        h.focus_pane(other);
        assert_ne!(agent, other);
        assert!(h.app.enqueue_notification(
            crate::app::notifications::NotifySource::HostInternal,
            notification
        ));
        assert_eq!(
            h.app.pending_notifications.len(),
            1,
            "agent event stays in the original notification panel"
        );
        let view = h.app.agents_view(plexi_protocol::FleetFilter::All);
        let row = view
            .tasks
            .iter()
            .flat_map(|t| &t.rows)
            .find(|r| r.pane_id == agent)
            .unwrap();
        assert_eq!(row.events[0].body, "Need a branch");
    }
}

#[cfg(test)]
mod attention_tests {
    use crate::testing::HostHarness;
    use plexi_protocol::{AgentState, HostRequest};

    #[test]
    fn attention_cycles_needs_you_blocked_done_and_wraps() {
        let mut h = HostHarness::new();
        let first = h.add_focused_terminal();
        let mut ids = Vec::new();
        for state in [
            AgentState::NeedsYou,
            AgentState::Blocked,
            AgentState::Completed,
        ] {
            let id = if ids.is_empty() {
                first
            } else {
                h.app.split_focused(true, None, false, false, None);
                h.app.fleet_focused_pane().unwrap()
            };
            h.app.windows[0].panes.get_mut(&id).unwrap().set_agent(Some(
                plexi_protocol::PaneAgentState {
                    pane_id: id,
                    state,
                    agent: "pi".into(),
                    detail: None,
                    session_id: None,
                },
            ));
            ids.push(id);
        }
        let other = h.add_test_pane();
        h.focus_pane(other);
        for expected in [ids[0], ids[1], ids[2], ids[0]] {
            assert_eq!(h.app.next_blocked_agent(), Some(expected));
            assert_eq!(h.app.fleet_focused_pane(), Some(expected));
        }
    }

    #[test]
    fn attention_empty_does_not_move_focus_and_shows_feedback() {
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        assert_eq!(h.app.next_blocked_agent(), None);
        assert_eq!(h.app.fleet_focused_pane(), Some(pane));
        assert!(h.app.agent_attention.toast_until.is_some());
    }

    #[test]
    fn attention_cli_dispatch_uses_same_selector() {
        let mut h = HostHarness::new();
        let id = h.add_focused_terminal();
        h.app.windows[0].panes.get_mut(&id).unwrap().set_agent(Some(
            plexi_protocol::PaneAgentState {
                pane_id: id,
                state: AgentState::NeedsYou,
                agent: "pi".into(),
                detail: None,
                session_id: None,
            },
        ));
        let other = h.add_test_pane();
        h.focus_pane(other);
        let response = crate::testing::reply::expect("next");
        h.app.handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostSystem, HostRequest::AgentNext {
            response_file: response.clone(),
        });
        let value: serde_json::Value =
            serde_json::from_str(&crate::testing::reply::text(&response)).unwrap();
        assert_eq!(value["pane_id"], id);
        assert_eq!(h.app.fleet_focused_pane(), Some(id));
    }

    #[test]
    fn attention_report_feeds_both_surfaces_and_debounces() {
        let mut h = HostHarness::new();
        h.app.notifications_enabled = true;
        let agent = h.add_focused_terminal();
        let other = h.add_test_pane();
        h.focus_pane(other);
        let report = HostRequest::SetAgentState {
            pane_id: agent,
            state: AgentState::NeedsYou,
            agent: "pi".into(),
            detail: Some("Which branch?".into()),
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        };
        h.inject_ipc(report.clone());
        h.inject_ipc(report);
        h.hidden_frame();
        let notifications: Vec<_> = h
            .app
            .pending_notifications
            .iter()
            .filter(|n| n.agent_source_pane() == agent)
            .collect();
        assert_eq!(notifications.len(), 1);
        assert!(h.app.notification_is_visible(notifications[0]));
        assert_eq!(
            notifications[0].source_context_id,
            h.app.windows[0].context_id
        );
        let view = h.app.agents_view(plexi_protocol::FleetFilter::All);
        let row = view
            .tasks
            .iter()
            .flat_map(|t| &t.rows)
            .find(|r| r.pane_id == agent)
            .unwrap();
        assert_eq!(row.events[0], notifications[0].agent_event());
        assert!(row.events[0].body.contains("Which branch?"));
    }

    #[test]
    fn non_attention_state_report_withdraws_agent_attention_and_preserves_broker_permission_request(
    ) {
        let mut h = HostHarness::new();
        h.app.notifications_enabled = true;
        let agent = h.add_focused_terminal();
        let other = h.add_test_pane();
        h.focus_pane(other);

        // 1. Agent reports needs_you -> files NeedsYouKind::Question, appears in open_items and agent next.
        h.inject_ipc(HostRequest::SetAgentState {
            pane_id: agent,
            state: AgentState::NeedsYou,
            agent: "test".into(),
            detail: Some("Which branch?".into()),
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();

        let items = crate::app::attention_queue::open_needs_you_items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, crate::broker::gate::NeedsYouKind::Question);
        let question_id = items[0].id.clone();

        // 2. Agent reports idle -> withdraws its attention item without recording an approval,
        // clears the attention notification, and removes the agent from `agent next`.
        h.inject_ipc(HostRequest::SetAgentState {
            pane_id: agent,
            state: AgentState::Idle,
            agent: "test".into(),
            detail: None,
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();

        assert!(
            crate::app::attention_queue::open_needs_you_items().is_empty(),
            "attention card must be cleared when agent transitions to idle"
        );
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .unwrap();
        let settled = monitor
            .host_records()
            .question(&question_id)
            .expect("settled item");
        assert_eq!(
            settled.resolution,
            Some(crate::broker::gate::NeedsYouResolution::Denied),
            "withdrawn item must not be recorded as an approval"
        );
        assert!(
            h.app
                .pending_notifications
                .iter()
                .all(|n| n.agent_source_pane() != agent),
            "agent-attention notification must be removed"
        );

        let response = crate::testing::reply::expect("next");
        h.app.handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostSystem, HostRequest::AgentNext {
            response_file: response.clone(),
        });
        let value: serde_json::Value =
            serde_json::from_str(&crate::testing::reply::text(&response)).unwrap();
        assert!(
            value["pane_id"].is_null(),
            "plexi agent next --json must return null after agent returns to idle"
        );
        assert_eq!(
            h.app.fleet_focused_pane(),
            Some(other),
            "focus must not move when no agents need attention"
        );

        // 3. Also verify working and completed withdraw blocked/needs_you items,
        // while a broker-filed PermissionRequest is NOT withdrawn by an agent state report.
        h.inject_ipc(HostRequest::SetAgentState {
            pane_id: agent,
            state: AgentState::Blocked,
            agent: "test".into(),
            detail: Some("Waiting on input".into()),
            session_id: Some("sess-1".into()),
            event: None,
            blocked_reason: None,
            hook: None,
        });
        let perm_req_id = monitor
            .file_needs_you_with_details(
                crate::broker::gate::NeedsYouFile {
                    kind: crate::broker::gate::NeedsYouKind::PermissionRequest,
                    actor: crate::broker::principal::RecordOwner::Pane(
                        h.app.pane_principal(agent).unwrap(),
                    ),
                    resource: "git.push".into(),
                    summary: "tool 'git.push' was denied".into(),
                    expires_at: None,
                    run_tag: Some("sess-1".into()),
                },
                Some(crate::broker::gate::NeedsYouDetails {
                    pane_id: Some(agent),
                    tool: Some("git.push".into()),
                    ..Default::default()
                }),
            )
            .unwrap();
        h.hidden_frame();
        assert_eq!(crate::app::attention_queue::open_needs_you_items().len(), 2);

        h.inject_ipc(HostRequest::SetAgentState {
            pane_id: agent,
            state: AgentState::Working,
            agent: "test".into(),
            detail: None,
            session_id: Some("sess-1".into()),
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();

        let remaining = crate::app::attention_queue::open_needs_you_items();
        assert_eq!(
            remaining.len(),
            1,
            "broker PermissionRequest must survive agent state report"
        );
        assert_eq!(remaining[0].id, perm_req_id);
        assert_eq!(
            remaining[0].kind,
            crate::broker::gate::NeedsYouKind::PermissionRequest
        );

        // 4. Verify completed also withdraws an open agent needs_you item.
        monitor
            .resolve_needs_you_from(
                &perm_req_id,
                false,
                crate::broker::gate::ResolveSurface::Desktop,
            )
            .unwrap();
        h.inject_ipc(HostRequest::SetAgentState {
            pane_id: agent,
            state: AgentState::NeedsYou,
            agent: "test".into(),
            detail: Some("Final check?".into()),
            session_id: Some("sess-1".into()),
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();
        assert_eq!(crate::app::attention_queue::open_needs_you_items().len(), 1);

        h.inject_ipc(HostRequest::SetAgentState {
            pane_id: agent,
            state: AgentState::Completed,
            agent: "test".into(),
            detail: None,
            session_id: Some("sess-1".into()),
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();
        assert!(
            crate::app::attention_queue::open_needs_you_items().is_empty(),
            "completed state report must withdraw the agent's open needs-you item"
        );
    }
}

#[derive(Default)]
pub(crate) struct AttentionState {
    dock: crate::platform::attention::DockState,
    pub(crate) reports:
        std::collections::HashMap<u64, (crate::broker::principal::PanePrincipal, AgentState)>,
    pub(crate) pending_os: Vec<(
        crate::broker::principal::PanePrincipal,
        AgentState,
        crate::agent::fleet::AgentEvent,
    )>,
    toast_until: Option<std::time::Instant>,
}

impl PlexiApp {
    pub(crate) fn report_agent_attention(
        &mut self,
        pane_id: u64,
        state: &AgentState,
        detail: Option<&str>,
    ) {
        let Some(owner) = self.pane_principal(pane_id) else {
            return;
        };
        let report = (owner.clone(), state.clone());
        if self.agent_attention.reports.get(&pane_id) == Some(&report) {
            return;
        }
        self.agent_attention.reports.insert(pane_id, report);
        self.agent_attention
            .pending_os
            .retain(|(prior, _, _)| prior != &owner);
        if !matches!(
            state,
            AgentState::NeedsYou
                | AgentState::Blocked
                | AgentState::Completed
                | AgentState::ExitedUnreported
        ) {
            self.clear_agent_attention_notification(&owner);
            return;
        }
        let role = self
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane_id))
            .and_then(|p| {
                let t = p.as_terminal()?;
                let h = t
                    .agent_harness
                    .as_deref()
                    .or_else(|| p.agent().map(|a| a.agent.as_str()));
                Some(crate::agent::fleet::resolve_agent_label(
                    t.agent_role.as_deref(),
                    h,
                    t.name.as_deref(),
                ))
            })
            .unwrap_or_else(|| "Agent".to_string());
        let event = crate::agent::fleet::AgentEvent {
            title: format!("{role} · pane #{pane_id}"),
            body: detail
                .filter(|s| !s.is_empty())
                .unwrap_or(match state {
                    AgentState::Completed => "Completed",
                    AgentState::ExitedUnreported => "Warning: exited without report",
                    _ => "blocked (no reason reported)",
                })
                .to_owned(),
        };
        // Both inboxes read this same event through the notification queue.
        let mut notification =
            super::notifications::PendingNotification::from_agent_event(&owner, &event);
        if let Some(win) = self.windows.iter().find(|w| w.panes.contains_key(&pane_id)) {
            notification.source_context_id = win.context_id;
            notification.source_window_id = win.window_id;
        }
        self.pending_notifications
            .retain(|n| n.notify_id != notification.notify_id);
        self.enqueue_notification(
            super::notifications::NotifySource::HostInternal,
            notification,
        );
        if matches!(state, AgentState::NeedsYou | AgentState::Blocked)
            || (*state == AgentState::Completed && !self.pane_has_parent_agent(pane_id))
        {
            self.agent_attention
                .pending_os
                .push((owner, state.clone(), event));
        }
    }

    pub(crate) fn pane_has_parent_agent(&self, pane_id: u64) -> bool {
        if let Some(t) = self
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane_id))
            .and_then(|p| p.as_terminal())
        {
            let spawner = crate::broker::pane_authority::Spawner::parse(t.spawned_by.as_deref());
            if spawner.is_agent() {
                return true;
            }
            if spawner.ends_parent_walk() {
                return false;
            }
        }
        let parent_id = self
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane_id))
            .and_then(|p| p.as_terminal())
            .and_then(|t| t.parent_pane_id)
            .or_else(|| {
                self.fleet_history
                    .borrow()
                    .iter()
                    .rev()
                    .find(|r| r.pane_id == pane_id)
                    .and_then(|r| r.parent_pane_id)
            });
        let Some(parent_id) = parent_id else {
            return false;
        };
        if let Some(pane) = self.windows.iter().find_map(|w| w.panes.get(&parent_id)) {
            if let Some(t) = pane.as_terminal() {
                if t.is_agent_pane() {
                    return true;
                }
            }
        }
        self.fleet_history
            .borrow()
            .iter()
            .any(|r| r.pane_id == parent_id)
    }

    pub(crate) fn open_agent_done_result(
        &mut self,
        record: &crate::broker::gate::NeedsYouRecord,
    ) -> Option<std::path::PathBuf> {
        let pane_id = record.actor.pane().and_then(|owner| {
            (self.pane_principal(owner.number()).as_ref() == Some(owner)).then_some(owner.number())
        });
        let result_path = record
            .details
            .as_ref()
            .and_then(|d| d.preview_refs.first().map(String::as_str))
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                if !record.resource.starts_with("pane:") && !record.resource.is_empty() {
                    Some(std::path::PathBuf::from(&record.resource))
                } else {
                    None
                }
            })
            .or_else(|| {
                pane_id.and_then(|id| {
                    self.windows.iter().find_map(|w| {
                        let t = w.panes.get(&id)?.as_terminal()?;
                        let base = t
                            .initial_cwd
                            .as_ref()
                            .or(t.standby_cwd.as_ref())
                            .unwrap_or(&w.path);
                        Some(
                            base.join(".plexi")
                                .join("results")
                                .join(id.to_string())
                                .join("RESULT.md"),
                        )
                    })
                })
            });
        if let Some(ref path) = result_path {
            let path_str = path.to_string_lossy().into_owned();
            if let Err(e) = self.launch_view_by_id_with_layout(
                "text-editor",
                Some("split_h".into()),
                &[path_str],
                None,
            ) {
                log::warn!(
                    "attention: open result viewer failed for {}: {e}",
                    path.display()
                );
            } else {
                log::info!("attention: opened agent result {}", path.display());
            }
        }
        if let Some(id) = pane_id {
            self.mark_agent_seen(id);
        }
        match crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()) {
            Ok(monitor) => {
                if let Err(error) = monitor.close_agent_done_item(&record.id) {
                    log::info!("attention: result item {} left open: {error}", record.id);
                }
            }
            Err(error) => log::error!("attention: result item left open: {error}"),
        }
        result_path
    }

    fn clear_agent_attention_notification(
        &mut self,
        owner: &crate::broker::principal::PanePrincipal,
    ) {
        let notify_id = super::notifications::PendingNotification::agent_attention_id(owner);
        let before = self.pending_notifications.len();
        self.pending_notifications
            .retain(|n| n.notify_id != notify_id);
        if self.pending_notifications.len() != before {
            self.save_notifications();
            self.sync_attention_queue();
        }
    }

    pub(crate) fn withdraw_agent_attention_items(
        &mut self,
        pane_id: u64,
        end: crate::broker::gate::AgentQuestionEnd,
    ) {
        let Some(owner) = self.pane_principal(pane_id) else {
            return;
        };
        // A prompt still on screen keeps its row.
        let held: Vec<String> = self
            .terminal_incarnation(pane_id)
            .map(|t| {
                t.open_prompts
                    .iter()
                    .filter_map(|prompt| prompt.needs_you_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let withdrawn =
            match crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
            {
                Ok(monitor) => monitor.withdraw_agent_needs_you(&owner, end, &held),
                Err(error) => {
                    log::error!("attention: agent items not withdrawn: {error}");
                    Vec::new()
                }
            };
        if !withdrawn.is_empty() {
            log::info!(
                "attention: withdrew {} agent needs-you item(s) for pane_id={pane_id} reason={}: {:?}",
                withdrawn.len(),
                end.as_str(),
                withdrawn
            );
        }
        if held.is_empty() {
            self.clear_agent_attention_notification(&owner);
        }
    }

    pub(crate) fn service_agent_attention(&mut self, ctx: &egui::Context) {
        for agent in self.agent_inputs().into_iter().filter(|a| a.live) {
            // The rest of the turn that ran `agent done` is not news.
            if agent.state == AgentState::Working
                && self
                    .terminal_incarnation(agent.pane_id)
                    .is_some_and(|t| t.completion_stands())
            {
                continue;
            }
            let detail = agent.blocked_on.as_ref().map(|reason| reason.label());
            self.report_agent_attention(agent.pane_id, &agent.state, detail.as_deref());
        }

        let enabled = !cfg!(test)
            && self
                .config
                .agents
                .as_ref()
                .and_then(|a| a.os_notifications)
                .unwrap_or(true);
        let focused = crate::platform::attention::app_focused(ctx);
        let attention = self.config.attention.unwrap_or_default();
        crate::ui::activity::set_attention(
            ctx,
            attention,
            crate::platform::attention::reduce_motion(),
        );
        self.agent_attention.dock.sync(
            crate::app::attention_queue::open_needs_you_items()
                .into_iter()
                .map(|item| item.id)
                .collect(),
            attention.dock.unwrap_or_default(),
            focused,
        );
        let live: std::collections::HashSet<_> = self
            .windows
            .iter()
            .flat_map(|w| w.panes.keys().copied())
            .collect();
        self.agent_attention
            .reports
            .retain(|id, _| live.contains(id));
        for (owner, state, event) in std::mem::take(&mut self.agent_attention.pending_os) {
            let pane_id = owner.number();
            if should_raise_attention(
                enabled,
                focused,
                self.pane_principal(pane_id).as_ref() == Some(&owner),
            ) {
                crate::platform::attention::raise(pane_id, &state, &event, ctx);
            }
        }
        for pane_id in crate::platform::attention::take_clicked() {
            if self.pane_navigate(pane_id) {
                self.show_host_window(ctx);
                log::info!("attention: notification click pane={pane_id}");
            } else {
                log::warn!("attention: notification target pane={pane_id} no longer exists");
            }
        }
    }

    /// Shared restore path for explicit app launches and notification clicks.
    pub(crate) fn show_host_window(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        crate::platform::attention::activate();
    }

    pub(crate) fn next_blocked_agent(&mut self) -> Option<u64> {
        // Use the same effective states as the Agents pane, including broker requests.
        let mut candidates = Vec::new();
        for agent in self.agent_inputs().into_iter().filter(|a| a.live) {
            let rank = match agent.state {
                AgentState::NeedsYou => 0,
                AgentState::Blocked => 1,
                _ if (agent.done_unseen || agent.state == AgentState::Completed) && !agent.seen => {
                    2
                }
                _ => continue,
            };
            candidates.push((rank, std::cmp::Reverse(agent.since), agent.pane_id));
        }
        candidates.sort_unstable();
        let ids: Vec<_> = candidates.into_iter().map(|(_, _, id)| id).collect();
        let target = next_attention_target(&ids, self.fleet_focused_pane());
        if let Some(id) = target {
            self.pane_navigate(id);
            self.mark_agent_seen(id);
            self.agent_attention.toast_until = None;
            log::info!("attention: next agent pane={id}");
        } else {
            self.agent_attention.toast_until =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(3));
            log::info!("attention: no agents need attention");
        }
        target
    }
}

fn next_attention_target(ids: &[u64], current: Option<u64>) -> Option<u64> {
    if ids.is_empty() {
        return None;
    }
    let next = current
        .and_then(|id| ids.iter().position(|candidate| *candidate == id))
        .map_or(0, |index| (index + 1) % ids.len());
    Some(ids[next])
}

fn should_raise_attention(enabled: bool, focused: bool, live: bool) -> bool {
    enabled && !focused && live
}

#[cfg(test)]
mod delivery_tests {
    #[test]
    fn attention_delivery_requires_enabled_unfocused_live_pane() {
        for enabled in [false, true] {
            for focused in [false, true] {
                for live in [false, true] {
                    assert_eq!(
                        super::should_raise_attention(enabled, focused, live),
                        (enabled, focused, live) == (true, false, true)
                    );
                }
            }
        }
    }
}
