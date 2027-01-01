//! The command palette: one field that finds commands, contexts and panes.

use crate::app::input_owner::OverlaySurface;
use crate::app::input_router::PlexiInput;
use crate::app::{FocusKind, PlexiApp};
use crate::host::keys::{palette_commands, Action};
use crate::ui::focus::SurfaceKey;
use crate::ui::hints::{HintBar, HintGroup};
use crate::ui::list::ListRow;
use crate::ui::overlay::ModalShell;
use crate::ui::style;
use crate::ui::text_field::TextField;
use egui::{Key, Modifiers};
use plexi_host_model::model::PaneId;

#[derive(Debug, Default)]
pub(crate) struct Palette {
    query: String,
    selected: usize,
    /// Scroll to the selected row: the keyboard moved the selection.
    reveal: bool,
    /// Enter was pressed. The row runs once the field has read the text typed
    /// before it in the same frame.
    run: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Target {
    Command(Action),
    Context(u64),
    Pane(PaneId),
}

#[derive(Debug, Clone)]
struct Row {
    target: Target,
    name: String,
    /// Where it is, or the key that does the same.
    detail: String,
    /// Lowercase words to match beyond the name.
    search: String,
}

/// How well `row` answers `words`, or `None` when a word is not in it. Lower
/// is better: a name that starts with the query, then a word of the name that
/// does, then anywhere in the name, then the other search words.
fn rank(row: &Row, words: &[String]) -> Option<usize> {
    let name = row.name.to_lowercase();
    words
        .iter()
        .map(|word| {
            if name.starts_with(word) {
                Some(0)
            } else if name.split_whitespace().any(|part| part.starts_with(word)) {
                Some(1)
            } else if name.contains(word) {
                Some(2)
            } else {
                row.search.contains(word).then_some(4)
            }
        })
        .sum()
}

fn filter(rows: Vec<Row>, query: &str) -> Vec<Row> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut ranked: Vec<(usize, Row)> = rows
        .into_iter()
        .filter_map(|row| Some((rank(&row, &words)?, row)))
        .collect();
    // Stable, so equal rows keep the order they were listed in.
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, row)| row).collect()
}

impl PlexiApp {
    pub(crate) fn open_palette(&mut self, query: &str) {
        self.palette = Some(Palette {
            query: query.to_string(),
            ..Default::default()
        });
        self.sync_dialog_focus();
    }

    pub(crate) fn close_palette(&mut self) {
        self.palette = None;
        self.sync_dialog_focus();
    }

    fn palette_rows(&self, query: &str) -> Vec<Row> {
        let mut rows = Vec::new();
        let focused = self.active_focused_pane_id();
        for context in self.router.iter() {
            let here = context.context_id == self.router.active().context_id;
            if !here {
                rows.push(Row {
                    target: Target::Context(context.context_id),
                    name: context.name.to_string(),
                    detail: "Context".to_string(),
                    search: format!("context {}", context.root.display()).to_lowercase(),
                });
            }
            let windows = self
                .windows
                .iter()
                .filter(|window| window.context_id == context.context_id);
            for pane in windows.flat_map(|window| window.panes.values()) {
                if Some(pane.id) == focused {
                    continue;
                }
                let folder = pane
                    .cwd()
                    .and_then(|cwd| Some(cwd.file_name()?.to_string_lossy().into_owned()))
                    .unwrap_or_default();
                rows.push(Row {
                    target: Target::Pane(pane.id),
                    name: pane
                        .display_name()
                        .map_or_else(|| "Terminal".to_string(), str::to_string),
                    detail: format!("Pane in {}", context.name),
                    search: format!("pane terminal {folder} {}", context.name).to_lowercase(),
                });
            }
        }
        // Panes in a stable order: a map has none.
        rows.sort_by_key(|row| match row.target {
            Target::Context(_) | Target::Command(_) => 0,
            Target::Pane(id) => id,
        });
        // With nothing typed, commands come first.
        let commands = palette_commands().map(|entry| Row {
            target: Target::Command(entry.command.clone()),
            name: entry.name.to_string(),
            detail: self
                .key_bindings
                .chord_for_action(&entry.command)
                .map(crate::ui::shortcuts::egui_chord_label)
                .unwrap_or_default(),
            search: format!("{} {}", entry.search_text, entry.description).to_lowercase(),
        });
        filter(commands.chain(rows).collect(), query)
    }

    pub(crate) fn palette_handle_key(&mut self, input: &mut PlexiInput) {
        let toggle = self.key_bindings.toggle_command_palette;
        let Some(palette) = &mut self.palette else {
            return;
        };
        if input.consume_key(Modifiers::NONE, Key::Escape)
            || input.consume_key_exact(toggle.0, toggle.1)
        {
            self.close_palette();
            return;
        }
        let mut pressed = |keys: &[(Modifiers, Key)]| {
            keys.iter()
                .any(|(modifiers, key)| input.consume_key(*modifiers, *key))
        };
        if pressed(&[
            (Modifiers::NONE, Key::ArrowDown),
            (Modifiers::COMMAND, Key::J),
        ]) {
            palette.selected += 1;
            palette.reveal = true;
        }
        if pressed(&[
            (Modifiers::NONE, Key::ArrowUp),
            (Modifiers::COMMAND, Key::K),
        ]) {
            palette.selected = palette.selected.saturating_sub(1);
            palette.reveal = true;
        }
        palette.run |= pressed(&[(Modifiers::NONE, Key::Enter)]);
    }

    // layout-gap: no layout-report matrix yet
    pub(crate) fn draw_palette(&mut self, ctx: &egui::Context) {
        let Some(mut palette) = self.palette.take() else {
            return;
        };
        let colors = self.colors;
        let max_height = ((ctx.content_rect().height() - 200.0) * 0.8).max(200.0);
        let mut chosen = None;
        let dismissed = ModalShell::centered("command_palette")
            .own_scroll()
            .width(style::MODAL_WIDTH_PALETTE)
            .show(ctx, &colors, |ui| {
                let before = palette.query.clone();
                TextField::singleline(
                    egui::Id::new("command_palette_query"),
                    "Find a command, context or pane",
                )
                .surface(SurfaceKey::Overlay(OverlaySurface::Layer(
                    FocusKind::CommandPalette,
                )))
                .show(ui, &mut palette.query, &colors);
                if palette.query != before {
                    palette.selected = 0;
                    palette.reveal = true;
                }
                ui.add_space(style::SPACE_SM);
                let rows = self.palette_rows(&palette.query);
                palette.selected = palette.selected.min(rows.len().saturating_sub(1));
                if palette.run {
                    chosen = rows.get(palette.selected).map(|row| row.target.clone());
                }
                egui::ScrollArea::vertical()
                    .id_salt("command_palette_rows")
                    .max_height(max_height)
                    .show(ui, |ui| {
                        for (index, row) in rows.iter().enumerate() {
                            let selected = index == palette.selected;
                            let shown = ListRow::new(&row.name)
                                .meta(&row.detail)
                                .dense()
                                .selected(selected)
                                .show(ui, &colors);
                            if selected {
                                shown.scroll_into_view(ui, palette.reveal);
                            }
                            if shown.row_clicked() {
                                chosen = Some(row.target.clone());
                            }
                        }
                        if rows.is_empty() {
                            crate::ui::typography::caption(ui, "Nothing matches.", &colors);
                        }
                    });
                ui.add_space(style::SPACE_SM);
                HintBar::new(&[
                    HintGroup::new(&["\u{2191}", "\u{2193}"], "move"),
                    HintGroup::new(&["\u{21b5}"], "run"),
                    HintGroup::new(&["esc"], "close"),
                ])
                .show(ui, &colors);
            })
            .dismissed;
        palette.reveal = false;
        palette.run = false;
        if dismissed || chosen.is_some() {
            self.close_palette();
        } else {
            self.palette = Some(palette);
        }
        match chosen {
            Some(Target::Command(action)) => self.dispatch_host_action(action, ctx),
            Some(Target::Context(context_id)) => {
                if let Some(idx) = self.router.position(|c| c.context_id == context_id) {
                    self.switch_workspace(idx);
                }
            }
            Some(Target::Pane(pane_id)) => {
                self.pane_navigate(pane_id);
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, search: &str) -> Row {
        Row {
            target: Target::Context(0),
            name: name.to_string(),
            detail: String::new(),
            search: search.to_string(),
        }
    }

    #[test]
    fn better_matches_come_first_and_every_word_must_match() {
        let rows = vec![
            row("Close tab", ""),
            row("Next tab", "forward"),
            row("Tabulate", ""),
            row("Zoom", "tab"),
            row("Quit", ""),
        ];
        let names = |query: &str| -> Vec<String> {
            filter(rows.clone(), query)
                .into_iter()
                .map(|row| row.name)
                .collect()
        };
        assert_eq!(names("tab"), ["Tabulate", "Close tab", "Next tab", "Zoom"]);
        assert_eq!(names("TAB ne"), ["Next tab"]);
        assert_eq!(names("").len(), rows.len());
        assert!(names("nothing").is_empty());
    }

}
