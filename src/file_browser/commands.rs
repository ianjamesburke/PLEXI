//! The Explorer's registry commands (stint 1937): its no-input actions as
//! command ids, shared by Cmd+P and the menus built on them. Each is offered
//! with the folder and selection it will act on, and refuses at dispatch when
//! the Explorer has since moved to another folder.

use super::{
    helpers::ColumnId, FileBrowserAction, FileBrowserView, FileExplorerIntent, FileOperation,
    KeyMods, EXPLORER_KEYS,
};
use crate::host::keys::{ViewCommandOffer, ViewCommandScope, ViewCommands};

/// What an Explorer command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Copy,
    Cut,
    Paste,
    CopyPath,
    MoveToTrash,
    RevealInFinder,
    ToggleHidden,
    SortBy(ColumnId),
    QuickLook,
}

impl Verb {
    /// The key action that does the same, whose first `EXPLORER_KEYS` row is
    /// the chord a command row shows.
    fn key_action(self) -> Option<FileBrowserAction> {
        Some(match self {
            Self::Copy => FileBrowserAction::Copy,
            Self::Cut => FileBrowserAction::Cut,
            Self::Paste => FileBrowserAction::Paste,
            Self::CopyPath => FileBrowserAction::CopyPath,
            Self::MoveToTrash => FileBrowserAction::MoveToTrash,
            Self::ToggleHidden => FileBrowserAction::ToggleHidden,
            Self::QuickLook => FileBrowserAction::ToggleQuickLook,
            Self::RevealInFinder | Self::SortBy(_) => return None,
        })
    }

    fn needs_selection(self) -> bool {
        matches!(
            self,
            Self::Copy
                | Self::Cut
                | Self::CopyPath
                | Self::MoveToTrash
                | Self::RevealInFinder
                | Self::QuickLook
        )
    }
}

struct ExplorerCommand {
    id: &'static str,
    title: &'static str,
    description: &'static str,
    search_text: &'static str,
    verb: Verb,
}

const fn command(
    id: &'static str,
    title: &'static str,
    description: &'static str,
    search_text: &'static str,
    verb: Verb,
) -> ExplorerCommand {
    ExplorerCommand {
        id,
        title,
        description,
        search_text,
        verb,
    }
}

/// Every Explorer command, in palette order.
const EXPLORER_COMMANDS: &[ExplorerCommand] = &[
    command(
        "explorer/copy",
        "Copy",
        "Copy the selected items",
        "explorer files copy clipboard duplicate",
        Verb::Copy,
    ),
    command(
        "explorer/cut",
        "Cut",
        "Cut the selected items to move them",
        "explorer files cut move clipboard",
        Verb::Cut,
    ),
    command(
        "explorer/paste",
        "Paste",
        "Paste copied or cut items into this folder",
        "explorer files paste clipboard move",
        Verb::Paste,
    ),
    command(
        "explorer/copy-path",
        "Copy Path",
        "Copy the selected items' paths",
        "explorer files copy path clipboard location",
        Verb::CopyPath,
    ),
    command(
        "explorer/move-to-trash",
        "Move to Trash",
        "Move the selected items to the Trash after confirming",
        "explorer files move to trash delete remove bin",
        Verb::MoveToTrash,
    ),
    command(
        "explorer/reveal-in-finder",
        "Reveal in Finder",
        "Show the selected items in Finder",
        "explorer files reveal in finder show locate",
        Verb::RevealInFinder,
    ),
    command(
        "explorer/toggle-hidden",
        "Show / Hide Hidden Files",
        "Show or hide files whose names start with a dot",
        "explorer files show hide hidden dotfiles",
        Verb::ToggleHidden,
    ),
    command(
        "explorer/sort-by-name",
        "Sort by Name",
        "Sort by name; again to reverse",
        "explorer files sort order by name",
        Verb::SortBy(ColumnId::Name),
    ),
    command(
        "explorer/sort-by-kind",
        "Sort by Kind",
        "Sort by kind; again to reverse",
        "explorer files sort order by kind type",
        Verb::SortBy(ColumnId::Kind),
    ),
    command(
        "explorer/sort-by-size",
        "Sort by Size",
        "Sort by size; again to reverse",
        "explorer files sort order by size",
        Verb::SortBy(ColumnId::Size),
    ),
    command(
        "explorer/sort-by-modified",
        "Sort by Date Modified",
        "Sort by date modified; again to reverse",
        "explorer files sort order by date modified newest",
        Verb::SortBy(ColumnId::Modified),
    ),
    command(
        "explorer/sort-by-created",
        "Sort by Date Created",
        "Sort by date created; again to reverse",
        "explorer files sort order by date created",
        Verb::SortBy(ColumnId::Created),
    ),
    command(
        "explorer/sort-by-extension",
        "Sort by Extension",
        "Sort by extension; again to reverse",
        "explorer files sort order by extension",
        Verb::SortBy(ColumnId::Extension),
    ),
    command(
        "explorer/sort-by-permissions",
        "Sort by Permissions",
        "Sort by permissions; again to reverse",
        "explorer files sort order by permissions",
        Verb::SortBy(ColumnId::Permissions),
    ),
    command(
        "explorer/quick-look",
        "Quick Look",
        "Preview the selected item",
        "explorer files quick look preview peek",
        Verb::QuickLook,
    ),
];

const SELECT_FIRST: &str = "Select an item first";
const COPY_FIRST: &str = "Copy or cut an item first";

/// The chord of `action`'s first `EXPLORER_KEYS` row.
fn chord(action: &FileBrowserAction) -> Option<(egui::Modifiers, egui::Key)> {
    let row = EXPLORER_KEYS.iter().find(|row| row.action == *action)?;
    let modifiers = match row.mods {
        KeyMods::Cmd { shift: false } => egui::Modifiers::COMMAND,
        KeyMods::Cmd { shift: true } => egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        KeyMods::Bare | KeyMods::NoCmd | KeyMods::Any => egui::Modifiers::NONE,
    };
    Some((modifiers, row.key))
}

impl FileBrowserView {
    fn command_unavailable(&self, verb: Verb, scope: &ViewCommandScope) -> Option<&'static str> {
        if verb.needs_selection() && scope.selection.is_empty() {
            Some(SELECT_FIRST)
        } else if verb == Verb::Paste && self.operation_clipboard.is_none() {
            Some(COPY_FIRST)
        } else {
            None
        }
    }

    pub(super) fn explorer_commands(&self) -> ViewCommands {
        let scope = ViewCommandScope {
            folder: self.cwd.clone(),
            selection: self.selected_paths(),
        };
        let offers = EXPLORER_COMMANDS
            .iter()
            .map(|command| ViewCommandOffer {
                id: command.id,
                title: command.title,
                description: command.description,
                search_text: command.search_text,
                chord: command.verb.key_action().as_ref().and_then(chord),
                unavailable: self.command_unavailable(command.verb, &scope),
            })
            .collect();
        ViewCommands {
            owner: "Explorer",
            scope,
            offers,
        }
    }

    /// Run `id` on the folder and selection captured with it. Keys and
    /// commands share the operations, so Move to Trash opens the same
    /// confirmation as Cmd+Backspace.
    pub(super) fn run_explorer_command(
        &mut self,
        id: &str,
        scope: &ViewCommandScope,
    ) -> Result<(), String> {
        let command = EXPLORER_COMMANDS
            .iter()
            .find(|command| command.id == id)
            .ok_or_else(|| format!("{id} is not an Explorer command."))?;
        let title = command.title;
        if scope.folder != self.cwd {
            return Err(format!(
                "{title} is unavailable: the Explorer moved to another folder. Reopen the command palette to try again."
            ));
        }
        if let Some(reason) = self.command_unavailable(command.verb, scope) {
            return Err(format!("{title} is unavailable: {reason}."));
        }
        log::info!(
            "file_browser: command {id} folder='{}' selected={}",
            scope.folder.display(),
            scope.selection.len()
        );
        let paths = scope.selection.clone();
        match command.verb {
            Verb::Copy => self.stage_paths(FileOperation::Copy, paths),
            Verb::Cut => self.stage_paths(FileOperation::Cut, paths),
            Verb::Paste => {
                if let Err(err) = self.paste_into_current_dir() {
                    self.error = Some(err);
                }
            }
            Verb::CopyPath => self.copy_paths(&paths),
            Verb::MoveToTrash => self.request_move_to_trash(paths),
            Verb::RevealInFinder => {
                for path in paths {
                    self.execute_intent(FileExplorerIntent::Reveal { path })?;
                }
            }
            Verb::ToggleHidden => {
                self.change_prefs(|prefs| prefs.show_hidden = !prefs.show_hidden);
            }
            Verb::SortBy(column) => self.change_prefs(|prefs| prefs.toggle_sort(column)),
            Verb::QuickLook => {
                let primary = self.selected_entry().map(|entry| entry.path.clone());
                let target = match primary {
                    Some(path) if paths.contains(&path) => path,
                    _ => paths.first().cloned().unwrap_or_default(),
                };
                self.select_path(&target);
                if self.selected_entry().map(|entry| &entry.path) != Some(&target) {
                    return Err(format!(
                        "{title} is unavailable: {} is no longer in this folder.",
                        target.display()
                    ));
                }
                self.dismiss_quick_look();
                self.toggle_quick_look();
            }
        }
        Ok(())
    }
}
