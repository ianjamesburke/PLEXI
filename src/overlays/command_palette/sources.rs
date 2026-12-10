//! Answering the palette's stops: command rows, files, previews.

use super::*;

impl PlexiApp {
    /// The Commands stop's source: today's rows for `raw_query`, and the
    /// pane-pip decoration of each row that carries one. Files and agents
    /// never appear here; they have their own stops.
    pub(super) fn palette_command_rows(
        &mut self,
        raw_query: &str,
    ) -> (
        Vec<PickerRow>,
        std::collections::HashMap<RowKey, ListRowPips>,
        std::collections::HashMap<RowKey, CommandRowId>,
    ) {
        #[cfg(test)]
        palette_test_log::source_called();
        let query = normalized_palette_query(raw_query);

        // ── Window entries (active context first, then by visit recency) ──
        // Two-tier sort: panes whose window belongs to the active context float
        // above panes in other contexts. Within each tier, recency wins.
        // Mirrors macOS Cmd+Tab — current plugin's windows first.
        let active_win_id = self.windows[self.active_window].window_id;
        let active_ctx_id = self.windows[self.active_window].context_id;
        let active_focused_tile = self.windows[self.active_window].focused_pane;

        let rank_of = |win_id: u64| -> (usize, usize) {
            let in_active_ctx = self
                .windows
                .iter()
                .find(|w| w.window_id == win_id)
                .map(|w| w.context_id == active_ctx_id)
                .unwrap_or(false);
            let tier = if in_active_ctx { 0 } else { 1 };
            let recency = if win_id == active_win_id {
                0
            } else {
                self.context_visit_history
                    .iter()
                    .position(|&id| id == win_id)
                    .map(|p| p + 1)
                    .unwrap_or(usize::MAX)
            };
            (tier, recency)
        };

        let mut entries: Vec<PaletteEntry> = Vec::new();

        let context_names: Vec<(u64, String)> = self
            .router
            .iter()
            .map(|c| (c.context_id, c.name.to_string()))
            .collect();

        let ctx_entries: Vec<PaletteEntry> = {
            // Context-scoped unpacking: the ACTIVE context expands to one row
            // per pane (each carrying a single status pip), while every OTHER
            // context collapses to one `ctx` row carrying its full pip strip.
            // A non-empty query pierces the collapse — matching pane names
            // surface from inactive contexts so the palette stays a global
            // jump tool.
            // Every context stays addressable here, including parked contexts
            // and metadata that outlived its last live window. A parked
            // context is always collapsed, even in the all-parked case where
            // it happens to be the active router context.
            struct CtxInfo {
                ctx_id: u64,
                name: String,
                parked: bool,
                resolved: Option<(usize, u64)>,
            }
            let mut contexts: Vec<CtxInfo> = Vec::new();
            for ctx_meta in self.router.iter() {
                let resolved =
                    self.context_active_window
                        .get(&ctx_meta.context_id)
                        .copied()
                        .and_then(|id| {
                            self.windows.iter().enumerate().find(|(_, w)| {
                                w.window_id == id && w.context_id == ctx_meta.context_id
                            })
                        })
                        .or_else(|| {
                            self.windows
                                .iter()
                                .enumerate()
                                .find(|(_, w)| w.context_id == ctx_meta.context_id)
                        });
                contexts.push(CtxInfo {
                    ctx_id: ctx_meta.context_id,
                    name: ctx_meta.name.to_string(),
                    parked: ctx_meta.parked,
                    resolved: resolved.map(|(win_idx, win)| (win_idx, win.window_id)),
                });
            }
            // rank_of already tiers active-context windows first, then recency.
            contexts.sort_by_key(|c| {
                c.resolved
                    .map(|(_, window_id)| rank_of(window_id))
                    .unwrap_or((2, usize::MAX))
            });

            let mut ctx_entries: Vec<PaletteEntry> = Vec::new();
            for c in &contexts {
                let Some((_win_idx, window_id)) = c.resolved else {
                    let search_text = searchable_text(&[c.name.as_str(), "parked unavailable"]);
                    if query.is_empty() || search_text.contains(&query) {
                        ctx_entries.push(PaletteEntry::UnavailableContext {
                            name: c.name.clone(),
                            search_text,
                        });
                    }
                    continue;
                };
                if c.ctx_id == active_ctx_id && !c.parked {
                    // Active context — unpack every pane, one pip each.
                    for row in palette_pane_rows_for_context(
                        &self.windows,
                        &self.context_active_window,
                        &context_names,
                        c.ctx_id,
                        active_win_id,
                        active_focused_tile,
                        &self.pane_focus_history,
                    ) {
                        let search_text = searchable_text(&[row.name.as_str(), c.name.as_str()]);
                        if query.is_empty() || search_text.contains(&query) {
                            ctx_entries.push(PaletteEntry::Context {
                                target: PaletteFocusTarget {
                                    context_id: c.ctx_id,
                                    window_id: row.window_id,
                                    pane_id: Some(row.pane_id),
                                },
                                name: row.name,
                                workspace_name: c.name.clone(),
                                metadata_chips: vec![row.chip],
                                pane_pips: Some(row.pips),
                                search_text,
                            });
                        }
                    }
                } else {
                    // Inactive and parked contexts — one collapsed row, full
                    // pip strip. Search still pierces the collapse below.
                    let search_text = searchable_text(&[c.name.as_str()]);
                    if query.is_empty() || search_text.contains(&query) {
                        ctx_entries.push(PaletteEntry::Context {
                            target: PaletteFocusTarget {
                                context_id: c.ctx_id,
                                window_id,
                                pane_id: None,
                            },
                            name: c.name.clone(),
                            workspace_name: if c.parked {
                                "Parked".to_string()
                            } else {
                                String::new()
                            },
                            metadata_chips: if c.parked {
                                vec!["ctx", "parked"]
                            } else {
                                vec!["ctx"]
                            },
                            pane_pips: palette_pips_for_context(
                                &self.windows,
                                &self.context_active_window,
                                c.ctx_id,
                                Some(active_win_id),
                            ),
                            search_text,
                        });
                    }
                    if !query.is_empty() {
                        // Search pierces the collapse — match on pane name only,
                        // so typing a context name keeps the single ctx row.
                        for row in palette_pane_rows_for_context(
                            &self.windows,
                            &self.context_active_window,
                            &context_names,
                            c.ctx_id,
                            active_win_id,
                            active_focused_tile,
                            &self.pane_focus_history,
                        ) {
                            // A context-name match keeps this context collapsed.
                            // Only the pane's own title pierces the collapse.
                            let search_text = searchable_text(&[row.name.as_str()]);
                            if inactive_pane_matches_query(&row.name, &query) {
                                ctx_entries.push(PaletteEntry::Context {
                                    target: PaletteFocusTarget {
                                        context_id: c.ctx_id,
                                        window_id: row.window_id,
                                        pane_id: Some(row.pane_id),
                                    },
                                    name: row.name,
                                    workspace_name: if c.parked {
                                        format!("Parked · {}", c.name)
                                    } else {
                                        c.name.clone()
                                    },
                                    metadata_chips: if c.parked {
                                        vec![row.chip, "parked"]
                                    } else {
                                        vec![row.chip]
                                    },
                                    pane_pips: Some(row.pips),
                                    search_text,
                                });
                            }
                        }
                    }
                }
            }

            ctx_entries
        };
        entries.extend(ctx_entries);

        // ── Note entries ────────────────────────────────────────────────────
        for note in self
            .palette_notes
            .iter()
            .filter(|_| !self.config.core_only.unwrap_or(false))
        {
            let search_text = searchable_text(&[note.title.as_str(), note.search_text.as_str()]);
            let matches = query.is_empty() || search_text.contains(&query);
            if matches {
                entries.push(PaletteEntry::Note {
                    path: note.path.clone(),
                    title: note.title.clone(),
                    preview: note.preview.clone(),
                    search_text,
                });
            }
        }

        // ── Workspace-aware plugin entries ────────────────────────────────────
        // Use the workspace root cached at palette-open time (not re-resolved
        // per frame) to avoid filesystem traversal in the egui draw loop.
        //
        // The palette is a viewer surface for the focused window, not a
        // resource owner (stint 0724 Phase B) — it resolves its view by the
        // focused pane's own resolved workspace root via
        // `RegistryViews::view_for_root`, a synchronous per-root cache. No
        // staleness comparison is needed the way the old single shared
        // `PluginRegistry` required: a root already seen is a cache hit, and a
        // never-seen root loads on this first access.
        let focused_workspace_root = self.palette_workspace_root.clone();
        let home = dirs::home_dir();
        let rescan_cwd = focused_workspace_root
            .as_deref()
            .or(home.as_deref())
            .unwrap_or(std::path::Path::new("/"));

        if self.palette_sources.view_commands.is_none() {
            let invoking = self.palette_sources.invocation.as_ref().map(|i| i.focus);
            self.palette_sources.view_commands = Some(self.context_view_commands(
                invoking.map_or(active_ctx_id, |focus| focus.context_id),
                invoking.and_then(|focus| focus.pane_id),
            ));
        }
        let host_commands: Vec<_> = discover_commands(
            self.registries.view_for_root(rescan_cwd),
            focused_workspace_root.as_deref(),
            &self.palette_commands,
        )
        .collect();
        let view_commands = self.palette_sources.view_commands.iter().flatten().cloned();
        // Ranking is stable, so insertion order breaks ties. With a query the
        // invoking view's commands lead, so an equal match for what the
        // person is looking at comes first: `rename` in an Explorer lists
        // Rename file above Rename pane (stint 1938). The empty palette keeps
        // the host's commands first.
        let registered: Vec<_> = if query.is_empty() {
            host_commands.into_iter().chain(view_commands).collect()
        } else {
            view_commands.chain(host_commands).collect()
        };
        // A ready build has a pinned, versioned row. An explicit search can
        // still explain why the restart command is unavailable before then.
        let show_restart = !query.is_empty() && self.update_status.ready().is_none();
        let missing_workspace_config =
            self.palette_config_workspace_root.is_some() && !self.palette_workspace_config_exists;

        entries.extend(registered.into_iter().filter_map(|mut entry| {
            if entry.action == PaletteCommand::RestartToUpdate && !show_restart {
                return None;
            }
            if entry.action == PaletteCommand::OpenWorkspaceConfig && missing_workspace_config {
                entry.name = "Open config: this repo (not created yet)".into();
            }
            let chips = match &entry.action {
                PaletteCommand::LaunchApp(_, source) => {
                    plugin_metadata_chips(*source != crate::app::registry::RegistrySource::Global)
                        .to_vec()
                }
                PaletteCommand::RunUserCommand(_, Some(scope)) => vec!["run", scope.as_str()],
                _ => vec!["cmd"],
            };
            let entry = PaletteEntry::Command(entry, chips);
            entry.matches_query(&query).then_some(entry)
        }));

        if let Some(entry) = update_ready_entry(self.update_status.ready(), &query) {
            entries.push(entry);
        }
        let mut rows = Vec::with_capacity(entries.len());
        let mut pips = std::collections::HashMap::new();
        let mut targets = std::collections::HashMap::new();
        let invocation = self.palette_sources.invocation.as_ref();
        let invoking_pane_label = invocation.and_then(|invocation| {
            let pane = invocation.focus.pane_id?;
            let window = self
                .windows
                .iter()
                .find(|window| window.window_id == invocation.focus.window_id)?;
            window
                .panes
                .get(&pane)
                .map(|pane| pane_row_identity(pane, &context_names).0)
        });
        let selection_label = invocation.and_then(|invocation| {
            let selection = invocation.selection.as_ref()?;
            Some(format!("{} selected panes", selection.panes.len()))
        });
        for entry in entries {
            let target = entry.row_id();
            let shortcut = target
                .registered_command()
                .and_then(|command| self.palette_shortcut(command));
            let (mut row, row_pips) = entry.into_row(&query, shortcut);
            if let CommandRowId::Command(command) = &target {
                row.unavailable = self
                    .registered_command_unavailable(command)
                    .or(row.unavailable);
                if let Some(entry) = command.palette_entry() {
                    let target_label = match entry.target {
                        CommandTarget::Pane => invoking_pane_label.as_deref(),
                        CommandTarget::Selection => selection_label.as_deref(),
                        _ => None,
                    };
                    if let Some(label) = target_label {
                        row.secondary = format!("{label} · {}", row.secondary);
                    }
                }
            }
            if let Some(row_pips) = row_pips {
                pips.insert(row.key.clone(), row_pips);
            }
            targets.insert(row.key.clone(), target);
            rows.push(row);
        }
        (rows, pips, targets)
    }

    /// Ask the preview worker for `row`'s preview. Its path comes from the
    /// answer the row belongs to.
    pub(super) fn load_palette_preview(
        &mut self,
        row: RowKey,
        kind: plexi_host_model::picker::PreviewRef,
    ) {
        let path = self
            .palette_answer
            .as_ref()
            .and_then(|answer| answer.targets.get(&row))
            .and_then(|target| match target {
                PaletteTarget::File(path) => Some(path.clone()),
                PaletteTarget::Command(_) | PaletteTarget::AssignShortcut(_) => None,
            });
        let Some(path) = path else {
            log::warn!("palette: a preview was asked for a row with no file");
            return;
        };
        if self.palette_sources.preview.is_none() {
            match PreviewLoader::spawn(std::sync::Arc::clone(&self.ui_wake)) {
                Ok(loader) => self.palette_sources.preview = Some(loader),
                Err(error) => {
                    log::warn!("palette: {error}");
                    self.apply_palette_command(PickerCommand::Preview {
                        row,
                        body: plexi_host_model::picker::PreviewBody::Note(format!(
                            "Could not read: {error}"
                        )),
                    });
                    return;
                }
            }
        }
        if let Some(loader) = self.palette_sources.preview.as_mut() {
            loader.load(row, path, kind);
        }
        // Nothing else wakes the host when a read never answers.
        self.ctx
            .request_repaint_after(crate::host::picker_sources::preview::PREVIEW_TIMEOUT);
    }

    /// Install finished previews, uploading an image's texture here, in
    /// `App::logic`. A preview for a row no longer loading is the reducer's
    /// to drop; its pixels are never uploaded.
    fn drain_palette_previews(&mut self) {
        let Some(loader) = self.palette_sources.preview.as_mut() else {
            return;
        };
        for done in loader.poll(std::time::Instant::now()) {
            let wanted = self.host.picker(PickerId::Palette).is_some_and(|picker| {
                picker.selected() == Some(&done.row)
                    && matches!(picker.preview(), Some(PreviewStatus::Loading))
            });
            if wanted {
                if let Some(pixels) = &done.pixels {
                    let size = [pixels.width() as usize, pixels.height() as usize];
                    let image = egui::ColorImage::from_rgba_unmultiplied(size, pixels.as_raw());
                    let texture = self.ctx.load_texture(
                        "palette-preview",
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.palette_sources.texture = Some((done.row.clone(), texture));
                }
            }
            self.apply_palette_command(PickerCommand::Preview {
                row: done.row,
                body: done.body,
            });
        }
    }

    /// Answer the Files stop: ask the index worker once per generation and
    /// install whatever it answered since. The first Files query of a
    /// session fixes the context root and refreshes its index.
    fn answer_palette_files(&mut self, generation: u64, query: &str) {
        let sources = &mut self.palette_sources;
        if sources.files.is_none() {
            match FileIndex::spawn(
                std::sync::Arc::new(crate::host::picker_sources::files::walk_root),
                std::sync::Arc::clone(&self.ui_wake),
            ) {
                Ok(index) => sources.files = Some(index),
                Err(error) => {
                    log::warn!("palette: {error}");
                    return;
                }
            }
        }
        let Some(index) = sources.files.as_ref() else {
            return;
        };
        let root = match &sources.root {
            Some(root) => root.clone(),
            None => {
                let root = self.router.active().root.clone();
                log::info!("palette: Files stop lists the active context root");
                index.refresh(root.clone());
                sources.root = Some(root.clone());
                root
            }
        };
        if sources.asked != Some(generation) {
            index.query(
                root,
                query.to_owned(),
                generation,
                sources.usage.book().clone(),
            );
            sources.asked = Some(generation);
        }
        for answer in index.answers() {
            if answer.generation != generation {
                continue;
            }
            let mut targets = std::collections::HashMap::new();
            let rows: Vec<PickerRow> = answer
                .hits
                .into_iter()
                .map(|hit| {
                    targets.insert(hit.key.clone(), PaletteTarget::File(hit.path.clone()));
                    file_row(hit)
                })
                .collect();
            self.palette_answer = Some(PaletteAnswer {
                generation,
                pips: std::collections::HashMap::new(),
                targets,
                agent_targets: Default::default(),
            });
            self.apply_palette_command(PickerCommand::Rows {
                generation,
                rows,
                coverage: answer.coverage,
            });
        }
    }

    /// Answer the open stop's current query: a new query's first answer, and
    /// every later pass so live rows (pane state, context pips, update ready)
    /// stay current. Serviced from `App::logic`, never from drawing.
    pub(crate) fn refresh_command_palette(&mut self) {
        if let Some(command) = self.palette_sources.queued_binding_edit.take() {
            self.open_binding_config(&command);
        }
        self.drain_palette_opens();
        self.palette_sources.usage.poll();
        self.drain_palette_previews();
        self.drain_palette_agents_load();
        self.service_palette_agent_activation();
        self.service_palette_form();
        let Some((source, query, generation)) = self
            .host
            .picker(PickerId::Palette)
            .filter(|picker| picker.is_open())
            // A form a menu opened has its one row and target already.
            .filter(|picker| !picker.form().is_some_and(|form| form.alone()))
            .map(|picker| {
                (
                    picker.active_stop().source,
                    picker.query().to_owned(),
                    picker.generation(),
                )
            })
        else {
            return;
        };
        // A deferred Enter completes only while the palette still owns input.
        if !self.palette_owns_input() {
            self.apply_palette_command(PickerCommand::Yield);
        }
        #[cfg(test)]
        if let Some(scripted) = palette_test_log::scripted_answer(generation, &query) {
            self.answer_scripted(generation, scripted);
            return;
        }
        let (rows, done) = match source {
            COMMANDS_SOURCE => {
                let (rows, pips, targets) = self.palette_command_rows(&query);
                // Installed with its rows: an Enter this answer completes
                // resolves against exactly this table.
                self.palette_answer = Some(PaletteAnswer {
                    generation,
                    pips,
                    targets: command_targets(targets),
                    agent_targets: Default::default(),
                });
                (rows, true)
            }
            FILES_SOURCE => {
                self.answer_palette_files(generation, &query);
                return;
            }
            AGENTS_SOURCE => {
                self.refresh_palette_agents();
                let (rows, agent_targets) = self.palette_agent_rows(&query);
                self.palette_answer = Some(PaletteAnswer {
                    generation,
                    pips: Default::default(),
                    targets: Default::default(),
                    agent_targets,
                });
                (rows, !self.palette_agents_load_pending())
            }
            other => {
                log::warn!("palette: no source '{other}'");
                (Vec::new(), true)
            }
        };
        self.apply_palette_command(PickerCommand::Rows {
            generation,
            rows,
            coverage: plexi_host_model::picker::Coverage::when(done),
        });
    }

    /// A scripted test answer in place of the Commands source, using the same
    /// app launch actions as discovery. Reject stale rows with their targets.
    #[cfg(test)]
    fn answer_scripted(&mut self, current: u64, scripted: Option<(u64, Vec<String>, bool)>) {
        let Some((generation, ids, done)) = scripted else {
            return;
        };
        let targets: std::collections::HashMap<RowKey, CommandRowId> = ids
            .iter()
            .map(|id| {
                let target = test_app_row_id(id);
                (target.key(), target)
            })
            .collect();
        let rows = ids
            .iter()
            .map(|id| PickerRow {
                key: test_app_row_id(id).key(),
                title: id.clone(),
                secondary: String::new(),
                chips: Vec::new(),
                group: "",
                group_rank: 0,
                score: None,
                file_match: None,
                pinned: false,
                unavailable: None,
                attention: None,
                inline_preview: None,
                actions: vec![test_app_row_id(id).action()],
                usage: None,
                modified: None,
                preview: None,
                fields: Vec::new(),
            })
            .collect();
        if generation == current {
            self.palette_answer = Some(PaletteAnswer {
                generation,
                pips: std::collections::HashMap::new(),
                targets: command_targets(targets),
                agent_targets: Default::default(),
            });
        }
        self.apply_palette_command(PickerCommand::Rows {
            generation,
            rows,
            coverage: plexi_host_model::picker::Coverage::when(done),
        });
    }
}
