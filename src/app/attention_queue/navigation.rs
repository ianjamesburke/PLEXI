//! Opening the queue list and overlay, and where a bar leads.

use super::*;

impl PlexiApp {
    /// Keep the queue's focus-stack opening in step with its visibility, at
    /// every write of `open` or `decision_overlay`: the queue opens on top of
    /// whatever owned input, and leaves the stack when neither shows.
    pub(crate) fn sync_attention_queue_layer(&mut self) {
        let shown = self.attention_queue.open || self.attention_queue.decision_overlay.is_some();
        let kind = crate::app::FocusKind::AttentionQueue;
        if shown && !self.focus_stack.contains(&kind) {
            self.focus_stack.open(kind, None);
            log::info!("focus: AttentionQueue opened on top");
        } else if !shown && self.focus_stack.dismiss(kind).is_some() {
            log::info!("focus: AttentionQueue left the stack");
        }
    }

    /// Toggle the pulled-up attention queue bar list (`Cmd+I`).
    pub fn toggle_attention_queue_list(&mut self) {
        if !self.attention_queue.open {
            self.open_attention_queue_list();
            return;
        }
        self.sync_attention_queue();
        // Covered by another surface: the toggle hands input back to the
        // queue rather than closing it.
        if self.focus_stack.top() != Some(crate::app::FocusKind::AttentionQueue) {
            self.focus_stack
                .promote(crate::app::FocusKind::AttentionQueue);
            log::info!("attention_queue: list brought back to the top");
            return;
        }
        self.attention_queue.open = false;
        self.sync_attention_queue_layer();
        self.sync_attention_queue();
        log::info!("attention_queue: closed list");
    }

    pub(crate) fn open_attention_queue_list(&mut self) {
        self.sync_attention_queue();
        self.attention_queue.open = true;
        self.attention_queue.selected_bar_id =
            self.attention_queue.items.first().map(|bar| bar.id.clone());
        self.attention_queue.scroll_to_selected = true;
        self.attention_queue.list_hint = None;
        self.sync_attention_queue_layer();
        self.mark_notices_seen();
        log::info!(
            "attention_queue: opened list (items={}, asks={})",
            self.attention_queue.total_count(),
            self.attention_queue.ask_count()
        );
    }

    /// Open a decision in place. Optionless asks open their source pane directly.
    pub fn open_decision_overlay_for_ask(&mut self, ask_id: &str) -> bool {
        self.sync_attention_queue();
        let Some(bar) = self
            .attention_queue
            .items
            .iter()
            .find(|b| {
                b.id == ask_id && matches!(b.category, QueueCategory::Ask | QueueCategory::Notice)
            })
            .cloned()
        else {
            return false;
        };
        let opened_review = match bar.source {
            QueueSource::RawWasmReview { request_id } => Some(self.open_raw_wasm_review(request_id)),
            QueueSource::CapabilityReview { request_id } => {
                Some(self.open_capability_review(bar.pane_id, request_id))
            }
            _ => None,
        };
        if let Some(opened) = opened_review {
            if !opened {
                return false;
            }
            self.attention_queue.open = false;
            self.attention_queue.decision_overlay = None;
            self.sync_attention_queue_layer();
            return true;
        }
        if bar.category == QueueCategory::Ask && bar.options.is_empty() {
            self.attention_queue.decision_overlay = None;
            self.sync_attention_queue_layer();
            self.activate_attention_bar(&bar);
            return true;
        }
        if bar.category == QueueCategory::Notice {
            self.attention_queue.seen_notice_ids.insert(bar.id.clone());
        }
        // The person opening the overlay on real input is the evidence that
        // nothing appeared by surprise (stint 1954); one the host raises, or
        // any open on an injected frame, keeps the arm delay.
        let request = crate::broker::consent::consent_request_key(&bar.id);
        let now = self.attention_queue.decision_time();
        if self.synthetic_input_frame {
            self.attention_queue.decision_guard.focus(request, now);
        } else {
            self.attention_queue
                .decision_guard
                .focus_armed(request, now);
        }
        let mut overlay = DecisionOverlayState::from_bar(&bar);
        if matches!(bar.source, QueueSource::EventConsent { .. })
            || self
                .pending_send_approvals
                .iter()
                .any(|send| send.pending_request_id == bar.id)
        {
            overlay.question = bar.summary.clone();
        }
        if let QueueSource::BrokerPending { request_id } = &bar.source {
            if let Some(ask) = PermissionMonitor::loaded(&crate::config::config_dir())
                .and_then(|monitor| monitor.host_records().pending_id(request_id))
            {
                match ask.tool.as_str() {
                    crate::broker::secret_folder::USE_FOLDER_TOOL => {
                        overlay.question = SECRET_FOLDER_QUESTION.to_string();
                    }
                    crate::host::plugin_admission::LOAD_INSTALLED_TOOL => {
                        overlay.question = "Allow this installed plugin to load?".to_string();
                    }
                    crate::host::plugin_admission::TRUST_FOLDER_TOOL => {
                        overlay.question = "Trust this folder to load plugins?".to_string();
                    }
                    _ => {}
                }
            }
        }
        if let QueueSource::NeedsYou {
            request_id,
            is_question: true,
            ..
        } = &bar.source
        {
            let group = PermissionMonitor::loaded(&crate::config::config_dir())
                .and_then(|monitor| monitor.host_records().question(request_id))
                .and_then(|row| row.details)
                .map(|details| details.claude_questions)
                .filter(|questions| !questions.is_empty());
            if let Some(questions) = group {
                overlay.grouped = Some(GroupedQuestionDraft {
                    drafts: vec![QuestionDraft::default(); questions.len()],
                    questions,
                    current: 0,
                });
                overlay.show_grouped_question();
            }
        }
        self.attention_queue.decision_overlay = Some(overlay);
        self.attention_queue.open = false;
        // A decision opens on top of whatever owned input.
        self.focus_stack
            .open(crate::app::FocusKind::AttentionQueue, Some(bar.id.clone()));
        self.sync_attention_queue();
        log::info!(
            "decision_overlay: opened without jumping ask_id={} pane_id={}",
            bar.id,
            bar.pane_id
        );
        true
    }

    pub(crate) fn find_parent_pane_id(&self, pane_id: u64) -> Option<u64> {
        use crate::broker::pane_authority::Spawner;
        if let Some(t) = self
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane_id))
            .and_then(|p| p.as_terminal())
        {
            if Spawner::parse(t.spawned_by.as_deref()).ends_parent_walk() {
                return None;
            }
            if let Some(pid) = t.parent_pane_id {
                return Some(pid);
            }
        }

        if let Some(record) = self
            .fleet_history
            .borrow()
            .iter()
            .rev()
            .find(|r| r.pane_id == pane_id)
        {
            if Spawner::parse(record.spawned_by.as_deref()).ends_parent_walk() {
                return None;
            }
            if let Some(pid) = record.parent_pane_id {
                return Some(pid);
            }
        }

        if let Some(&pid) = self.child_parent_panes.get(&pane_id) {
            return Some(pid);
        }

        None
    }

    pub(crate) fn find_agent_result_artifact_path(&self, pane_id: u64) -> Option<PathBuf> {
        // 1. Check workspace directories from live windows
        for w in &self.windows {
            let md = w
                .path
                .join(".plexi")
                .join("results")
                .join(pane_id.to_string())
                .join("RESULT.md");
            if md.is_file() {
                return Some(md);
            }
        }

        // 2. Check fleet history closed runs
        if let Some(r) = self
            .fleet_history
            .borrow()
            .iter()
            .rev()
            .find(|r| r.pane_id == pane_id)
        {
            let md = r
                .cwd
                .join(".plexi")
                .join("results")
                .join(pane_id.to_string())
                .join("RESULT.md");
            if md.is_file() {
                return Some(md);
            }
        }

        // 3. Check profile results directory
        let profile_md = crate::config::config_dir()
            .join("results")
            .join(pane_id.to_string())
            .join("RESULT.md");
        if profile_md.is_file() {
            return Some(profile_md);
        }

        // 4. Check NeedsYou records with preview_refs
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .ok()?;
        for rec in monitor.host_records().open() {
            let rec_pid =
                self.record_source_pane(&rec.actor, rec.details.as_ref().and_then(|d| d.pane_id));
            if rec_pid == Some(pane_id) {
                if let Some(p_str) = rec.details.as_ref().and_then(|d| d.preview_refs.first()) {
                    let p = PathBuf::from(p_str);
                    if p.is_file() {
                        return Some(p);
                    }
                }
                if !rec.resource.starts_with("pane:") && !rec.resource.is_empty() {
                    let p = PathBuf::from(&rec.resource);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }

        // 5. Try resolving through read_persisted_agent_result_in
        if let Ok((json_p, _, _)) = crate::cli::agent::read_persisted_agent_result_in(
            Some(&pane_id.to_string()),
            None,
            &crate::config::config_dir(),
        ) {
            let md = json_p.parent().unwrap_or(Path::new("")).join("RESULT.md");
            if md.is_file() {
                return Some(md);
            }
        }

        None
    }

    /// Profile-scoped fallback used when no persisted result artifact remains.
    ///
    /// This only identifies the fallback; it must stay side-effect-free because
    /// destination resolution is also used for preview and keyboard routing.
    fn fallback_result_artifact_path(&self, pane_id: u64) -> PathBuf {
        crate::config::config_dir()
            .join("results")
            .join(pane_id.to_string())
            .join("RESULT.md")
    }

    /// Materialize the fallback only when the person activates it for viewing.
    fn ensure_fallback_result_artifact(&self, pane_id: u64, path: &Path) -> std::io::Result<()> {
        if path.is_file() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let summary_str = self
            .child_result_events
            .get(&pane_id)
            .and_then(|ev| ev.summary.clone())
            .unwrap_or_else(|| format!("Result for pane {pane_id}"));
        let content = format!("# Agent Result\n\nPane: {pane_id}\n\n{summary_str}\n");
        std::fs::write(path, content)
    }

    /// Resolve the navigation destination for an attention queue item.
    ///
    /// For asks and notices, returns `DecisionOverlay`.
    /// For results:
    /// - If a live parent agent exists, returns `LiveParent(parent_id)` even if child is closed.
    /// - Otherwise (absent parent, non-agent parent, or human-started), falls back to:
    ///   - `SourcePane(pane_id)` if the source pane is still live.
    ///   - `ResultArtifact(path)` if the source pane is closed.
    pub fn resolve_attention_destination(&self, bar: &QueueBar) -> AttentionDestination {
        if matches!(bar.source, QueueSource::RawWasmReview { .. } | QueueSource::CapabilityReview { .. }) {
            return AttentionDestination::DecisionOverlay(bar.id.clone());
        }
        if bar.category == QueueCategory::Ask && bar.options.is_empty() {
            return AttentionDestination::SourcePane(bar.pane_id);
        }
        if matches!(bar.category, QueueCategory::Ask | QueueCategory::Notice) {
            return AttentionDestination::DecisionOverlay(bar.id.clone());
        }
        if bar.pane_id == 0 {
            return AttentionDestination::SourcePane(0);
        }

        if let Some(parent_id) = self.find_parent_pane_id(bar.pane_id) {
            if let Some(parent_pane) = self.windows.iter().find_map(|w| w.panes.get(&parent_id)) {
                if parent_pane.is_agent_pane() {
                    return AttentionDestination::LiveParent(parent_id);
                }
            }
        }

        if self.find_pane_in_any_window(bar.pane_id).is_some() {
            return AttentionDestination::SourcePane(bar.pane_id);
        }

        AttentionDestination::ResultArtifact(
            self.find_agent_result_artifact_path(bar.pane_id)
                .unwrap_or_else(|| self.fallback_result_artifact_path(bar.pane_id)),
        )
    }

    /// Explicit activation of an attention item from the queue or Tree Atlas.
    ///
    /// For asks with options and notices, opens the Decision Overlay in place.
    /// For optionless asks, jumps to the source pane.
    /// For results, navigates to the resolved destination (live parent, source pane,
    /// or result artifact) while leaving the child result reachable in the queue.
    pub fn activate_attention_bar(&mut self, bar: &QueueBar) -> AttentionDestination {
        let dest = self.resolve_attention_destination(bar);
        log::info!(
            "attention_queue: activating bar id={} category={:?} dest={:?}",
            bar.id,
            bar.category,
            dest
        );

        match &dest {
            AttentionDestination::DecisionOverlay(ask_id) => {
                self.open_decision_overlay_for_ask(ask_id);
            }
            AttentionDestination::LiveParent(parent_id) => {
                self.attention_queue.open = false;
                self.sync_attention_queue_layer();
                self.jump_to_pane_at_columns(*parent_id);
                log::info!(
                    "attention_queue: navigated result bar_id={} to live parent pane_id={}",
                    bar.id,
                    parent_id
                );
            }
            AttentionDestination::SourcePane(source_id) => {
                if self.find_pane_in_any_window(*source_id).is_none() {
                    self.attention_queue.transient_hint = Some((
                        "Source pane is no longer available".to_string(),
                        Instant::now(),
                    ));
                    log::info!(
                        "attention_queue: source pane unavailable bar_id={} pane_id={}",
                        bar.id,
                        source_id
                    );
                    return dest;
                }
                self.attention_queue.open = false;
                self.sync_attention_queue_layer();
                let navigated = self.jump_to_pane_at_columns(*source_id);
                if navigated
                    && bar.category == QueueCategory::Failed
                    && self.dismiss_queue_bar(&bar.id)
                {
                    log::info!(
                        "attention_queue: dismissed failed bar on activation id={}",
                        bar.id
                    );
                }
                log::info!(
                    "attention_queue: source pane navigation bar_id={} pane_id={} succeeded={}",
                    bar.id,
                    source_id,
                    navigated
                );
            }
            AttentionDestination::ResultArtifact(path) => {
                self.attention_queue.open = false;
                self.sync_attention_queue_layer();
                if bar.context_id != 0 && self.router.active().context_id != bar.context_id {
                    self.switch_to_context_restoring_last_pane(bar.context_id);
                }
                if let Err(error) = self.ensure_fallback_result_artifact(bar.pane_id, path) {
                    log::warn!(
                        "attention_queue: failed to materialize fallback result artifact {} for bar_id={}: {error}",
                        path.display(),
                        bar.id
                    );
                    return dest;
                }
                let path_str = path.to_string_lossy().into_owned();
                if let Err(e) = self.launch_view_by_id_with_layout(
                    "text-editor",
                    Some("split_h".into()),
                    &[path_str],
                    None,
                ) {
                    log::warn!(
                        "attention_queue: failed to open result viewer for {}: {e}",
                        path.display()
                    );
                } else {
                    log::info!(
                        "attention_queue: opened result artifact {} for bar_id={}",
                        path.display(),
                        bar.id
                    );
                }
            }
        }
        self.settle_agent_done_bar(bar);
        dest
    }

    /// Opening an agent-finished row is reading it: its notice closes and the
    /// agent counts as seen.
    fn settle_agent_done_bar(&mut self, bar: &QueueBar) {
        let QueueSource::NeedsYou { request_id, .. } = &bar.source else {
            return;
        };
        let monitor = match PermissionMonitor::for_profile(&crate::config::config_dir()) {
            Ok(monitor) => monitor,
            Err(error) => {
                log::error!("attention: result item {request_id} left open: {error}");
                return;
            }
        };
        let Some(record) = monitor
            .host_records()
            .question(request_id)
            .filter(|record| record.kind == NeedsYouKind::AgentDone)
        else {
            return;
        };
        if let Some(owner) = record.actor.pane() {
            if self.pane_principal(owner.number()).as_ref() == Some(owner) {
                self.mark_agent_seen(owner.number());
            }
        }
        match monitor.close_agent_done_item(request_id) {
            Ok(_) => log::info!("attention: closed agent result item {request_id} on open"),
            Err(error) => log::info!("attention: result item {request_id} left open: {error}"),
        }
        self.sync_attention_queue();
    }

    /// `Cmd+Alt+B`:
    /// - If inside the Decision Overlay: defer current ask and advance to the next ask.
    /// - Else if the focused pane has an open ask: open the Decision Overlay on it.
    /// - Else open the oldest ask.
    /// - If no asks exist: show a 1.5s hint.
    pub fn summon_decision_overlay(&mut self) {
        self.sync_attention_queue();
        let asks: Vec<QueueBar> = self
            .attention_queue
            .items
            .iter()
            .filter(|b| b.category == QueueCategory::Ask)
            .cloned()
            .collect();
        if asks.is_empty() {
            self.attention_queue.transient_hint = Some((NO_ASKS_HINT.to_string(), Instant::now()));
            log::info!("decision_overlay: Cmd+Alt+B with no open asks");
            return;
        }

        if let Some(ref current) = self.attention_queue.decision_overlay {
            let cur_id = current.ask_id.clone();
            let next_ask = asks
                .iter()
                .position(|a| a.id == cur_id)
                .map(|idx| &asks[(idx + 1) % asks.len()])
                .unwrap_or(&asks[0]);
            let next_id = next_ask.id.clone();
            let _ = self.open_decision_overlay_for_ask(&next_id);
            return;
        }

        if let Some(fp) = self.active_focused_pane_id() {
            if let Some(focused_ask) = asks.iter().find(|a| a.pane_id == fp) {
                let id = focused_ask.id.clone();
                let _ = self.open_decision_overlay_for_ask(&id);
                return;
            }
        }

        let oldest_id = asks[0].id.clone();
        let _ = self.open_decision_overlay_for_ask(&oldest_id);
    }
}
