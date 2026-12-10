//! Row entries: matching, ranking text and pane rows.

use super::*;

impl PaletteEntry {
    pub(super) fn row_id(&self) -> CommandRowId {
        match self {
            PaletteEntry::Command(entry, _) => CommandRowId::Command(entry.action.clone()),
            PaletteEntry::Context { target, .. } => CommandRowId::Focus(*target),
            PaletteEntry::UnavailableContext { name, .. } => {
                CommandRowId::Unavailable(name.clone())
            }
            PaletteEntry::Note { path, .. } => CommandRowId::Note(path.clone()),
            PaletteEntry::UpdateReady { version, .. } => CommandRowId::UpdateReady(version.clone()),
        }
    }

    /// Section header and group order.
    pub(super) fn group(&self) -> (&'static str, u32) {
        match self {
            PaletteEntry::UpdateReady { .. } => ("", 0),
            PaletteEntry::Context { .. } | PaletteEntry::UnavailableContext { .. } => {
                ("CONTEXTS", 0)
            }
            PaletteEntry::Note { .. } => ("NOTES", 2),
            PaletteEntry::Command(entry, _) => match entry.action {
                PaletteCommand::LaunchApp(..) => ("Plugins", 3),
                PaletteCommand::RunUserCommand(..) => ("RUN", 5),
                _ => ("COMMANDS", 4),
            },
        }
    }

    fn primary_label(&self) -> &str {
        match self {
            PaletteEntry::Command(entry, _) => &entry.name,
            PaletteEntry::Context { name, .. } | PaletteEntry::UnavailableContext { name, .. } => {
                name.as_str()
            }
            PaletteEntry::Note { title, .. } => title.as_str(),
            PaletteEntry::UpdateReady { .. } => "Restart to update",
        }
    }

    fn search_text_str(&self) -> &str {
        match self {
            PaletteEntry::Command(entry, _) => &entry.search_text,
            PaletteEntry::Context { search_text, .. }
            | PaletteEntry::UnavailableContext { search_text, .. }
            | PaletteEntry::Note { search_text, .. }
            | PaletteEntry::UpdateReady { search_text, .. } => search_text.as_str(),
        }
    }

    /// Match score for a non-empty normalized query, higher is better.
    fn score(&self, query: &str) -> Option<i64> {
        if query.is_empty() {
            return None;
        }
        let candidate = crate::search::CandidateInput::new(self.primary_label())
            .with_secondary(self.search_text_str());
        crate::search::score_candidate(query, &candidate, std::time::SystemTime::UNIX_EPOCH)
            .map(|m| m.total)
    }

    pub(super) fn matches_query(&self, query: &str) -> bool {
        if query.is_empty() || self.search_text_str().contains(query) {
            return true;
        }
        // Installed apps and saved commands have always matched by substring.
        if matches!(
            self,
            Self::Command(
                DiscoveredCommand {
                    action: PaletteCommand::LaunchApp(..) | PaletteCommand::RunUserCommand(..),
                    ..
                },
                _,
            )
        ) {
            return false;
        }
        crate::search::score_candidate(
            query,
            &crate::search::CandidateInput::new(self.primary_label()),
            std::time::SystemTime::UNIX_EPOCH,
        )
        .is_some()
    }

    /// The picker row for this entry, plus its pane-pip decoration.
    pub(super) fn into_row(
        self,
        query: &str,
        shortcut: Option<String>,
    ) -> (PickerRow, Option<ListRowPips>) {
        let id = self.row_id();
        let (group, group_rank) = self.group();
        let score = self.score(query);
        let mut unavailable = None;
        let mut pips = None;
        let mut fields = Vec::new();
        let (title, secondary, chips): (String, String, Vec<&'static str>) = match self {
            PaletteEntry::Command(entry, chips) => {
                fields = entry.fields;
                let description = entry.description;
                unavailable = entry.unavailable.map(Into::into);
                let shortcut = shortcut.or_else(|| entry.chord.map(shortcut_label));
                let secondary = match shortcut {
                    Some(shortcut) => format!("{description} · {shortcut}"),
                    None => description.into_owned(),
                };
                (entry.name.into_owned(), secondary, chips)
            }
            PaletteEntry::Context {
                name,
                workspace_name,
                metadata_chips,
                pane_pips,
                ..
            } => {
                pips = pane_pips;
                (name, workspace_name, metadata_chips)
            }
            PaletteEntry::UnavailableContext { name, .. } => {
                unavailable = Some(PARKED_UNAVAILABLE.into());
                (name, String::new(), vec!["ctx", "parked", "unavailable"])
            }
            PaletteEntry::Note { title, preview, .. } => (title, preview, vec!["text"]),
            PaletteEntry::UpdateReady { version, .. } => (
                format!("Update ready: v{version}"),
                match shortcut {
                    Some(shortcut) => format!(
                        "Restart to update · asks before closing running panes · {shortcut}"
                    ),
                    None => "Restart to update · asks before closing running panes".to_string(),
                },
                vec!["update"],
            ),
        };
        let mut actions = vec![id.action()];
        if id.assignable_command().is_some() {
            actions.push(ASSIGN_SHORTCUT);
        }
        let row = PickerRow {
            key: id.key(),
            title,
            secondary,
            chips,
            group,
            group_rank,
            score,
            file_match: None,
            pinned: matches!(id, CommandRowId::UpdateReady(_)),
            unavailable,
            attention: None,
            inline_preview: None,
            actions,
            usage: None,
            modified: None,
            preview: None,
            fields,
        };
        (row, pips)
    }
}

/// The pinned "Update ready" row, when a build is ready and the query matches.
pub(super) fn update_ready_entry(ready: Option<&str>, query: &str) -> Option<PaletteEntry> {
    let version = ready?;
    let entry = PaletteEntry::UpdateReady {
        version: version.to_string(),
        search_text: searchable_text(&[
            "update ready restart to update upgrade new version",
            version,
        ]),
    };
    entry.matches_query(query).then_some(entry)
}

pub(super) fn searchable_text(parts: &[&str]) -> String {
    parts.join(" ").to_lowercase()
}

pub(super) fn normalized_palette_query(query: &str) -> String {
    query.trim().to_lowercase()
}

pub(super) fn inactive_pane_matches_query(pane_name: &str, query: &str) -> bool {
    searchable_text(&[pane_name]).contains(query)
}

#[cfg(test)]
pub(super) fn palette_command_matches(query: &str) -> Vec<PaletteCommand> {
    palette_commands()
        .filter(|entry| entry.command != PaletteCommand::RestartToUpdate)
        .filter(|entry| query.is_empty() || entry.search_text.contains(query))
        .map(|entry| entry.command.clone())
        .collect()
}

pub(crate) fn plugin_metadata_chips(is_workspace_local: bool) -> &'static [&'static str] {
    match is_workspace_local {
        false => &["view"],
        true => &["view", "ws"],
    }
}

pub(super) fn palette_pips_for_context(
    windows: &[crate::host::context::Window],
    context_active_window: &std::collections::HashMap<u64, u64>,
    ctx_id: u64,
    fallback_active_window_id: Option<u64>,
) -> Option<ListRowPips> {
    let mut ctx_windows: Vec<usize> = windows
        .iter()
        .enumerate()
        .filter(|(_, w)| w.context_id == ctx_id)
        .map(|(idx, _)| idx)
        .collect();
    ctx_windows.sort_by_key(|&idx| {
        let w = &windows[idx];
        (w.grid_y, w.grid_x)
    });

    let mut pane_ids = Vec::new();
    for &win_idx in &ctx_windows {
        let win = &windows[win_idx];
        if let Some(root) = win.tree.root() {
            pane_ids.extend(crate::spatial::tiling::collect_pane_ids_spatial(
                &win.tree.tiles,
                root,
            ));
        }
    }
    if pane_ids.is_empty() {
        return None;
    }

    let active_window_id = context_active_window
        .get(&ctx_id)
        .copied()
        .or_else(|| {
            fallback_active_window_id.filter(|win_id| {
                windows
                    .iter()
                    .any(|w| w.window_id == *win_id && w.context_id == ctx_id)
            })
        })
        .or_else(|| ctx_windows.first().map(|idx| windows[*idx].window_id));

    let focused_pane_id = active_window_id
        .and_then(|active_win_id| windows.iter().find(|w| w.window_id == active_win_id))
        .and_then(|win| {
            win.focused_pane
                .and_then(|tile_id| match win.tree.tiles.get(tile_id) {
                    Some(egui_tiles::Tile::Pane(pid)) => Some(*pid),
                    _ => None,
                })
        });
    let focused_idx = focused_pane_id.and_then(|pid| pane_ids.iter().position(|&p| p == pid));
    let activities = pane_ids
        .iter()
        .map(|pane_id| {
            windows
                .iter()
                .filter(|w| w.context_id == ctx_id)
                .find_map(|w| w.panes.get(pane_id))
                .and_then(|pane| pane.effective_activity())
                .cloned()
        })
        .collect();

    Some(ListRowPips {
        count: pane_ids.len(),
        focused_idx,
        activities,
        static_health_pips: pane_ids
            .iter()
            .enumerate()
            .filter_map(|(idx, pane_id)| {
                windows
                    .iter()
                    .filter(|w| w.context_id == ctx_id)
                    .find_map(|w| w.panes.get(pane_id))
                    .is_some_and(|pane| pane.static_health_pip())
                    .then_some(idx)
            })
            .collect(),
    })
}

fn pane_recency_rank(
    active_window_id: u64,
    active_focused_tile: Option<egui_tiles::TileId>,
    focus_history: &[(u64, egui_tiles::TileId)],
    window_id: u64,
    tile_id: egui_tiles::TileId,
) -> usize {
    if window_id == active_window_id && active_focused_tile == Some(tile_id) {
        return 0;
    }

    focus_history
        .iter()
        .rev()
        .position(|(history_window_id, history_tile_id)| {
            *history_window_id == window_id && *history_tile_id == tile_id
        })
        .map(|idx| idx + 1)
        .unwrap_or(usize::MAX)
}

pub(super) fn palette_pane_rows_for_context(
    windows: &[crate::host::context::Window],
    context_active_window: &std::collections::HashMap<u64, u64>,
    context_names: &[(u64, String)],
    ctx_id: u64,
    host_active_window_id: u64,
    active_focused_tile: Option<egui_tiles::TileId>,
    focus_history: &[(u64, egui_tiles::TileId)],
) -> Vec<PaneRow> {
    let mut ctx_windows: Vec<usize> = windows
        .iter()
        .enumerate()
        .filter(|(_, w)| w.context_id == ctx_id)
        .map(|(idx, _)| idx)
        .collect();
    ctx_windows.sort_by_key(|&idx| {
        let w = &windows[idx];
        (w.grid_y, w.grid_x)
    });

    let context_focused_window_id = context_active_window
        .get(&ctx_id)
        .copied()
        .filter(|id| {
            windows
                .iter()
                .any(|w| w.window_id == *id && w.context_id == ctx_id)
        })
        .or_else(|| ctx_windows.first().map(|idx| windows[*idx].window_id));
    let focused_pane_id = context_focused_window_id
        .and_then(|active_win_id| windows.iter().find(|w| w.window_id == active_win_id))
        .and_then(|win| {
            win.focused_pane
                .and_then(|tile_id| match win.tree.tiles.get(tile_id) {
                    Some(egui_tiles::Tile::Pane(pid)) => Some(*pid),
                    _ => None,
                })
        });

    let mut rows = Vec::new();
    let mut spatial_idx = 0;
    for &win_idx in &ctx_windows {
        let win = &windows[win_idx];
        let Some(root) = win.tree.root() else {
            continue;
        };
        for pane_id in crate::spatial::tiling::collect_pane_ids_spatial(&win.tree.tiles, root) {
            let Some(pane) = win.panes.get(&pane_id) else {
                continue;
            };
            let Some(tile_id) = win.tree.tiles.find_pane(&pane_id) else {
                continue;
            };
            let (name, chip) = pane_row_identity(pane, context_names);
            rows.push(PaneRow {
                window_id: win.window_id,
                pane_id,
                name,
                chip,
                pips: ListRowPips {
                    count: 1,
                    focused_idx: (Some(pane_id) == focused_pane_id).then_some(0),
                    activities: vec![pane.effective_activity().cloned()],
                    static_health_pips: if pane.static_health_pip() {
                        vec![0]
                    } else {
                        Vec::new()
                    },
                },
                recency_rank: pane_recency_rank(
                    host_active_window_id,
                    active_focused_tile,
                    focus_history,
                    win.window_id,
                    tile_id,
                ),
                spatial_idx,
            });
            spatial_idx += 1;
        }
    }
    rows.sort_by_key(|row| (row.recency_rank, row.spatial_idx));
    rows
}

/// Display name + type chip for a palette pane row.
pub(super) fn pane_row_identity(
    pane: &crate::host::pane::Pane,
    context_names: &[(u64, String)],
) -> (String, &'static str) {
    match pane {
        crate::host::pane::Pane::Terminal(t) => (
            t.name
                .clone()
                .or_else(|| t.pty_title.clone())
                .unwrap_or_else(|| "terminal".to_string()),
            "term",
        ),
        crate::host::pane::Pane::View(a) => {
            let chip = if a.manifest_id == "text-editor" {
                "text"
            } else {
                "view"
            };
            let name = if a.name.is_empty() {
                a.runtime.display_name()
            } else {
                a.name.clone()
            };
            (name, chip)
        }
        crate::host::pane::Pane::Portal(p) => (
            context_names
                .iter()
                .find(|(id, _)| *id == p.target_context_id)
                .map(|(_, n)| n.clone())
                .unwrap_or_else(|| "sub-context".to_string()),
            "ctx",
        ),
    }
}

/// The experiment-off text, the same the CLI prints, for a command whose
/// view belongs to an experiment that is off.
pub(super) fn command_experiment_off(command: &PaletteCommand) -> Option<String> {
    let view = match command {
        PaletteCommand::OpenAssistant => "assistant",
        PaletteCommand::LaunchApp(id, _) => id.as_str(),
        _ => return None,
    };
    let feature = crate::pane_ops::create::release_feature_for_plugin_id(view)?;
    if crate::release::feature_enabled(feature) {
        return None;
    }
    log::info!(
        "palette: command={} needs experiment {}, which is off",
        crate::host::guest_text::shown(&command.command_id()),
        feature.key()
    );
    Some(crate::release::feature_unavailable_short_text(feature))
}

#[cfg(test)]
pub(super) fn palette_host_binding(
    bindings: &crate::host::keys::KeyBindings,
    command: &PaletteCommand,
) -> Option<(egui::Modifiers, egui::Key)> {
    bindings.chord_for_action(command)
}
