//! The routine scheduler.

use crate::app::PlexiApp;

impl PlexiApp {
    pub(crate) fn tick_scheduler(&mut self) {
        if self.config.core_only.unwrap_or(false) {
            if !self.scheduler.core_only_logged {
                log::info!("scheduler: {}", crate::app::core_only::routines_suspended());
                self.scheduler.core_only_logged = true;
            }
            return;
        }
        if !crate::release::feature_enabled(crate::release::ReleaseFeature::Routines) {
            if !self.scheduler.disabled_file_logged
                && self.router.iter().any(|ctx| {
                    ctx.root
                        .join(crate::host::scheduler::routines_file())
                        .is_file()
                })
            {
                log::info!("scheduler: routines are disabled; routines.toml ignored");
                self.scheduler.disabled_file_logged = true;
            }
            return;
        }

        // Load routines from every context root
        let roots: Vec<std::path::PathBuf> =
            self.router.iter().map(|ctx| ctx.root.clone()).collect();
        for root in &roots {
            let failures = self.scheduler.load_from_root(root);
            for f in failures {
                self.notify_routine_issue(root, &f.title, &f.body);
            }
        }

        let now = chrono::Local::now();
        let due = self.scheduler.due_routines(now);
        for idx in due {
            let (name, command, context_name, ephemeral, source_root) = {
                let entry = &self.scheduler.entries[idx];
                (
                    entry.routine.name.clone(),
                    entry.routine.command.clone(),
                    entry.routine.context.clone(),
                    entry.routine.ephemeral,
                    entry.source_root.clone(),
                )
            };

            // Overlap guard: while the previous run's pane is alive (exists
            // and its PTY child has not exited), skip — never stack panes.
            // Ephemeral panes free the routine when the command exits (the
            // pane auto-closes); a non-ephemeral pane frees it when its shell
            // session ends or the pane is closed — an exited "[process
            // exited]" placeholder never holds a routine hostage. The skip
            // does NOT stamp last_fire, so the routine fires on the next
            // tick after the run ends rather than waiting a full interval.
            if let Some(run) = self.scheduler.live_run(&source_root, &name) {
                let pane_id = run.pane_id;
                let skip_notified = run.skip_notified;
                if self.routine_run_is_alive(pane_id) {
                    log::info!(
                        "scheduler: routine '{name}' skipped — previous run's pane {pane_id} is still open"
                    );
                    if !skip_notified {
                        self.notify_routine_issue(
                            &source_root,
                            &format!("Routine '{name}' skipped"),
                            &format!(
                                "The previous run's pane ({pane_id}) is still running; the routine fires again once it exits or the pane is closed."
                            ),
                        );
                        self.scheduler.mark_skip_notified(&source_root, &name);
                    }
                    continue;
                }
                // Run ended (PTY child exited, or the pane vanished through a
                // path that skipped the close hook) — reap and fall through
                // to fire.
                self.scheduler.reap_run(&source_root, &name);
            }

            self.scheduler.mark_fired(idx, now);
            if let Some(pane_id) =
                self.fire_routine(&name, &command, &context_name, ephemeral, &source_root)
            {
                self.scheduler.register_run(&source_root, &name, pane_id);
                let root_key = source_root.display();
                self.scheduler
                    .clear_failure(&format!("{root_key}|{name}|context-missing"));
                self.scheduler
                    .clear_failure(&format!("{root_key}|{name}|spawn-failed"));
            }
        }
    }

    /// True while a routine run's pane exists and its PTY child has not
    /// exited. Liveness is this kernel fact (`PtyEvent::Exit` → `t.exited`)
    /// and never the `activity` sampler: activity is a UI affordance whose
    /// heuristics (fg pgid, child scan) go blind when the shell
    /// exec-optimises a bare command into itself — an ephemeral run's
    /// `zsh -c "sleep 30"` IS the sleep, has no children, and never moves
    /// the fg pgid, so sampling it read live runs as finished and stacked
    /// panes without bound.
    fn routine_run_is_alive(&self, pane_id: u64) -> bool {
        self.windows.iter().any(|w| {
            w.panes
                .get(&pane_id)
                .is_some_and(|p| p.as_terminal().is_some_and(|t| !t.exited))
        })
    }

    /// Surface a routine problem as a user-visible notification, scoped to the
    /// context that owns the routine's workspace root (global when no context
    /// matches). Routed through the single notification choke point.
    fn notify_routine_issue(&mut self, source_root: &std::path::Path, title: &str, body: &str) {
        let ctx_id = self
            .router
            .iter()
            .find(|c| c.root.as_path() == source_root)
            .map(|c| c.context_id);
        let (scope, source_context_id) = match ctx_id {
            Some(id) => (plexi_protocol::NotifyScope::Context, id),
            None => (plexi_protocol::NotifyScope::Global, 0),
        };
        let queued = self.enqueue_notification(
            crate::app::notifications::NotifySource::HostInternal,
            crate::app::notifications::PendingNotification {
                notify_id: crate::app::notifications::new_notify_id("routine"),
                source_context_id,
                title: title.to_string(),
                body: body.to_string(),
                scope,
                ..Default::default()
            },
        );
        log::info!(
            "scheduler: routine notification queued={queued} title_chars={} body_chars={}",
            title.chars().count(),
            body.chars().count()
        );
    }

    /// The pane a context-targeted terminal spawn splits beside: the first
    /// window of `context_id`, and that window's focused pane (or tree root).
    /// `None` when the context has no window or the window has no pane —
    /// nothing to split, so the spawn fails rather than landing elsewhere.
    /// Shared by the scheduler's `fire_routine` and the `context_name` spawn
    /// path (`plexi routine run`), so both doors target identically.
    pub(crate) fn context_spawn_target(
        &self,
        context_id: u64,
    ) -> Option<(usize, egui_tiles::TileId)> {
        let win_idx = self
            .windows
            .iter()
            .position(|w| w.context_id == context_id)?;
        let win = &self.windows[win_idx];
        let tile = win.focused_pane.or(win.tree.root)?;
        Some((win_idx, tile))
    }

    /// Fire a routine into its target context. Returns the spawned pane id,
    /// or `None` when the routine could not run (missing context, spawn
    /// failure) — both surfaced as notifications on transition into the
    /// failure state.
    pub(crate) fn fire_routine(
        &mut self,
        name: &str,
        command: &str,
        context_name: &str,
        ephemeral: bool,
        source_root: &std::path::Path,
    ) -> Option<u64> {
        log::info!(
            "scheduler: routine '{}' fired context='{}' ephemeral={}",
            name,
            context_name,
            ephemeral
        );

        // Find target context index. A named context is a *target*, not a
        // gate: the routine fires into it regardless of which context is
        // active, and is skipped only when no context by that name exists.
        let target_ctx_idx = if context_name.is_empty() {
            self.router.active_idx()
        } else {
            match self.router.position(|c| c.name == context_name) {
                Some(idx) => idx,
                None => {
                    log::warn!(
                        "scheduler: routine '{}' — context '{}' not found, skipping",
                        name,
                        context_name
                    );
                    let key = format!("{}|{name}|context-missing", source_root.display());
                    if self.scheduler.note_failure(key) {
                        self.notify_routine_issue(
                            source_root,
                            &format!("Routine '{name}' skipped"),
                            &format!(
                                "Context '{context_name}' does not exist — the routine cannot fire until it does."
                            ),
                        );
                    }
                    return None;
                }
            }
        };

        // Explicit-target spawn: never steer through router.set_active /
        // active_window — the target is a parameter, not ambient focus state
        // (stint 0574; "Don't switch global state to thread data" trap).
        let target_ctx_id = self.router.get(target_ctx_idx).context_id;
        let cwd = Some(self.router.get(target_ctx_idx).root.clone());
        let spawned = self
            .context_spawn_target(target_ctx_id)
            .and_then(|(win, tile)| {
                let context = self.pane_context_env_for_window(win);
                // The scheduler is the spawner: system provenance from the start.
                let launch = self.terminal_launch(
                    crate::broker::pane_authority::GrantSource::HostSystem,
                    context,
                    cwd,
                    Some(crate::pane_ops::construct::LaunchCommand {
                        command: command.to_string(),
                        close_on_exit: ephemeral,
                    }),
                );
                // vertical=true → side-by-side, matching the previous
                // split_focused(false, ..) behavior (its LinearDir is inverted).
                self.spawn_terminal_pane_at(
                    crate::pane_ops::create::SplitPlacement {
                        win_idx: win,
                        target_tile: tile,
                        vertical: true,
                        new_pane_first: false,
                        keep_focus: false,
                    },
                    launch,
                )
                .map_err(|error| log::warn!("scheduler: routine '{name}' pane: {error}"))
                .ok()
            });

        if let Some(pid) = spawned {
            self.record_pane_provenance(pid);
        }
        if spawned.is_none() {
            log::warn!("scheduler: routine '{name}' — failed to spawn a pane");
            let key = format!("{}|{name}|spawn-failed", source_root.display());
            if self.scheduler.note_failure(key) {
                self.notify_routine_issue(
                    source_root,
                    &format!("Routine '{name}' failed"),
                    "Could not spawn a pane for the routine's command.",
                );
            }
        }
        spawned
    }
}
