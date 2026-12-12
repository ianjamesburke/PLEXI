//! The Explorer's registry commands (stint 1937): its actions as command ids,
//! shared by Cmd+P and the menus built on them. Each is offered with the
//! folder and selection it will act on, and refuses at dispatch when the
//! Explorer has since moved to another folder. New File, New Folder and Go
//! to Folder take typed input in the palette's inline fields (stint 1394);
//! their values are checked before the form closes, so a taken name or a
//! missing folder is reported there.

use super::{
    helpers::{ColumnId, SortDirection},
    FileBrowserAction, FileBrowserView, FileOperation, KeyMods, EXPLORER_KEYS,
};
use crate::host::keys::{CommandMark, ViewCommandOffer, ViewCommandScope, ViewCommands};
use plexi_host_model::picker::PickerField;
use plexi_protocol::ArtifactOpenMode;
use std::path::{Path, PathBuf};

/// What an Explorer command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Copy,
    Cut,
    Paste,
    Duplicate,
    Back,
    Forward,
    CopyPath,
    MoveToTrash,
    RevealInFinder,
    OpenWithDefault,
    Rename,
    ToggleHidden,
    SortBy(ColumnId),
    QuickLook,
    NewFile,
    NewFolder,
    GoToFolder,
    ToggleFoldersFirst,
    CdTerminal,
    FilterFolder,
    SearchDeep,
}

impl Verb {
    /// The key action that does the same, whose first `EXPLORER_KEYS` row is
    /// the chord a command row shows.
    fn key_action(self) -> Option<FileBrowserAction> {
        Some(match self {
            Self::Copy => FileBrowserAction::Copy,
            Self::Cut => FileBrowserAction::Cut,
            Self::Paste => FileBrowserAction::Paste,
            Self::Duplicate => FileBrowserAction::Duplicate,
            Self::Back => FileBrowserAction::Back,
            Self::Forward => FileBrowserAction::Forward,
            Self::CopyPath => FileBrowserAction::CopyPath,
            Self::MoveToTrash => FileBrowserAction::MoveToTrash,
            Self::ToggleHidden => FileBrowserAction::ToggleHidden,
            Self::QuickLook => FileBrowserAction::ToggleQuickLook,
            Self::Rename => FileBrowserAction::Rename,
            Self::FilterFolder | Self::SearchDeep => FileBrowserAction::EnterSearch,
            Self::RevealInFinder
            | Self::OpenWithDefault
            | Self::SortBy(_)
            | Self::NewFile
            | Self::NewFolder
            | Self::GoToFolder
            | Self::ToggleFoldersFirst
            | Self::CdTerminal => return None,
        })
    }

    /// Acts on the selected items, so the row menu lists it; the rest act
    /// on the folder and are in the Actions menu and Cmd+P only.
    fn on_selection(self) -> bool {
        match self {
            Self::Copy
            | Self::Cut
            | Self::Duplicate
            | Self::CopyPath
            | Self::MoveToTrash
            | Self::RevealInFinder
            | Self::OpenWithDefault
            | Self::Rename
            | Self::QuickLook => true,
            Self::Paste
            | Self::Back
            | Self::Forward
            | Self::ToggleHidden
            | Self::SortBy(_)
            | Self::NewFile
            | Self::NewFolder
            | Self::GoToFolder
            | Self::ToggleFoldersFirst
            | Self::CdTerminal
            | Self::FilterFolder
            | Self::SearchDeep => false,
        }
    }

    /// The row menu lists it: the selection's commands, creating beside the
    /// item, and the sort choices, which sit at the bottom of every Explorer
    /// menu.
    fn in_row_menu(self) -> bool {
        self.on_selection() || matches!(self, Self::NewFile | Self::NewFolder | Self::SortBy(_))
    }

    /// The typed input it collects before it runs.
    fn field(self) -> Option<CommandField> {
        match self {
            Self::NewFile | Self::NewFolder => Some(CommandField::Name),
            Self::GoToFolder => Some(CommandField::Path),
            Self::Copy
            | Self::Cut
            | Self::Paste
            | Self::Duplicate
            | Self::Back
            | Self::Forward
            | Self::CopyPath
            | Self::MoveToTrash
            | Self::RevealInFinder
            | Self::OpenWithDefault
            | Self::Rename
            | Self::ToggleHidden
            | Self::SortBy(_)
            | Self::QuickLook
            | Self::ToggleFoldersFirst
            | Self::CdTerminal
            | Self::FilterFolder
            | Self::SearchDeep => None,
        }
    }
}

/// A command's one palette field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandField {
    /// A new entry's name in the captured folder.
    Name,
    /// A folder path; Tab completes it.
    Path,
}

impl CommandField {
    fn picker_field(self) -> PickerField {
        match self {
            Self::Name => PickerField::text("Name"),
            Self::Path => PickerField::completing("Path"),
        }
    }
}

struct ExplorerCommand {
    id: &'static str,
    /// The Cmd+P title.
    title: &'static str,
    /// The label in the Explorer's own menus; the title unless set.
    menu_title: &'static str,
    description: &'static str,
    search_text: &'static str,
    verb: Verb,
    /// The submenu the Explorer's own menus fold it into; Cmd+P lists it
    /// on its own under `title`.
    group: Option<&'static str>,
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
        menu_title: title,
        description,
        search_text,
        verb,
        group: None,
    }
}

impl ExplorerCommand {
    const fn in_menus_as(self, menu_title: &'static str) -> Self {
        Self { menu_title, ..self }
    }

    const fn in_group(self, group: &'static str) -> Self {
        Self {
            group: Some(group),
            ..self
        }
    }
}

/// Every Explorer command, in palette and menu order: the selection's
/// commands, then the folder's.
const EXPLORER_COMMANDS: &[ExplorerCommand] = &[
    command(
        "explorer/copy",
        "Copy",
        "Copy the selected items",
        "explorer files copy clipboard",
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
        "explorer/back",
        "Go Back",
        "Return to the folder visited before this one",
        "explorer files back previous history folder",
        Verb::Back,
    )
    .in_menus_as("Back"),
    command(
        "explorer/forward",
        "Go Forward",
        "Go to the folder Back came from",
        "explorer files forward next history folder",
        Verb::Forward,
    )
    .in_menus_as("Forward"),
    command(
        "explorer/copy-path",
        "Copy Path",
        "Copy the selected items' paths",
        "explorer files copy path clipboard location",
        Verb::CopyPath,
    ),
    command(
        "explorer/duplicate",
        "Duplicate",
        "Copy the selected items beside themselves as \"name copy\"",
        "explorer files duplicate copy clone",
        Verb::Duplicate,
    ),
    // "Rename file" reads apart from the host's Rename pane and Rename
    // context in Cmd+P; the Explorer's own menus say "Rename".
    command(
        "explorer/rename",
        "Rename file",
        "Rename the selected item",
        "rename file rename folder explorer files name",
        Verb::Rename,
    )
    .in_menus_as("Rename"),
    command(
        "explorer/open-with-default",
        "Open With Default App",
        "Open the selected items in their default macOS apps",
        "explorer files open with default app external",
        Verb::OpenWithDefault,
    ),
    command(
        "explorer/reveal-in-finder",
        "Reveal in Finder",
        "Show the selected items in Finder",
        "explorer files reveal in finder show locate",
        Verb::RevealInFinder,
    ),
    command(
        "explorer/quick-look",
        "Quick Look",
        "Preview the selected item",
        "explorer files quick look preview peek",
        Verb::QuickLook,
    ),
    command(
        "explorer/move-to-trash",
        "Move to Trash",
        "Move the selected items to the Trash after confirming",
        "explorer files move to trash delete remove bin",
        Verb::MoveToTrash,
    ),
    command(
        "explorer/new-file",
        "New File",
        "Create a file in this folder and open it; no extension makes it .md",
        "explorer files new file create touch note markdown",
        Verb::NewFile,
    ),
    command(
        "explorer/new-folder",
        "New Folder",
        "Create a folder in this folder",
        "explorer files new folder create directory mkdir",
        Verb::NewFolder,
    ),
    command(
        "explorer/go-to-folder",
        "Go to Folder",
        "Show the folder at a typed path; Tab completes",
        "explorer files go to folder path open directory cd navigate",
        Verb::GoToFolder,
    ),
    command(
        "explorer/filter-folder",
        "Filter This Folder",
        "Filter this folder's items by name",
        "explorer files filter find search name this folder",
        Verb::FilterFolder,
    ),
    command(
        "explorer/search-subfolders",
        "Search Subfolders and Contents",
        "Search names and file contents under this folder",
        "explorer files search find grep deep subfolders contents recursive",
        Verb::SearchDeep,
    ),
    command(
        "explorer/toggle-hidden",
        "Show / Hide Hidden Files",
        "Show or hide files whose names start with a dot",
        "explorer files show hide hidden dotfiles",
        Verb::ToggleHidden,
    ),
    command(
        "explorer/toggle-folders-first",
        "Folders on Top",
        "Keep folders above files, or sort them in with files",
        "explorer files folders first on top group directories",
        Verb::ToggleFoldersFirst,
    ),
    command(
        "explorer/cd-terminal",
        "cd Terminal Here",
        "Change the terminal this Explorer opened beside to this folder",
        "explorer files cd terminal change directory shell here",
        Verb::CdTerminal,
    ),
    command(
        "explorer/sort-by-name",
        "Sort by Name",
        "Sort by name; again to reverse",
        "explorer files sort order by name",
        Verb::SortBy(ColumnId::Name),
    )
    .in_menus_as("Name")
    .in_group("Sort by"),
    command(
        "explorer/sort-by-kind",
        "Sort by Kind",
        "Sort by kind; again to reverse",
        "explorer files sort order by kind type",
        Verb::SortBy(ColumnId::Kind),
    )
    .in_menus_as("Kind")
    .in_group("Sort by"),
    command(
        "explorer/sort-by-size",
        "Sort by Size",
        "Sort by size; again to reverse",
        "explorer files sort order by size",
        Verb::SortBy(ColumnId::Size),
    )
    .in_menus_as("Size")
    .in_group("Sort by"),
    command(
        "explorer/sort-by-modified",
        "Sort by Date Modified",
        "Sort by date modified; again to reverse",
        "explorer files sort order by date modified newest",
        Verb::SortBy(ColumnId::Modified),
    )
    .in_menus_as("Date Modified")
    .in_group("Sort by"),
    command(
        "explorer/sort-by-created",
        "Sort by Date Created",
        "Sort by date created; again to reverse",
        "explorer files sort order by date created",
        Verb::SortBy(ColumnId::Created),
    )
    .in_menus_as("Date Created")
    .in_group("Sort by"),
    command(
        "explorer/sort-by-extension",
        "Sort by Extension",
        "Sort by extension; again to reverse",
        "explorer files sort order by extension",
        Verb::SortBy(ColumnId::Extension),
    )
    .in_menus_as("Extension")
    .in_group("Sort by"),
    command(
        "explorer/sort-by-permissions",
        "Sort by Permissions",
        "Sort by permissions; again to reverse",
        "explorer files sort order by permissions",
        Verb::SortBy(ColumnId::Permissions),
    )
    .in_menus_as("Permissions")
    .in_group("Sort by"),
];

const SELECT_FIRST: &str = "Select an item first";
const SELECT_ONE: &str = "Select one item to rename";
const COPY_FIRST: &str = "Copy or cut an item first";
const NO_EARLIER_FOLDER: &str = "No earlier folder";
const NO_LATER_FOLDER: &str = "No later folder";
/// One paste, cut or duplicate runs at a time (stint 1935).
pub(super) const OPERATION_RUNNING: &str = "a paste, move or duplicate is still running";

pub(super) const DUPLICATE: &str = "explorer/duplicate";
pub(super) const BACK: &str = "explorer/back";
pub(super) const FORWARD: &str = "explorer/forward";

/// The chord of `action`'s first `EXPLORER_KEYS` row.
fn chord(action: &FileBrowserAction) -> Option<(egui::Modifiers, egui::Key)> {
    let row = EXPLORER_KEYS.iter().find(|row| row.action == *action)?;
    let modifiers = match row.mods {
        KeyMods::Cmd { shift: false } => egui::Modifiers::COMMAND,
        KeyMods::Cmd { shift: true } => egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        KeyMods::Ctrl => egui::Modifiers::CTRL,
        KeyMods::Bare | KeyMods::NoCmdOrCtrl | KeyMods::Any => egui::Modifiers::NONE,
    };
    Some((modifiers, row.key))
}

impl FileBrowserView {
    fn command_unavailable(&self, verb: Verb, scope: &ViewCommandScope) -> Option<&'static str> {
        if verb.on_selection() && scope.selection.is_empty() {
            Some(SELECT_FIRST)
        } else if verb == Verb::Rename && scope.selection.len() > 1 {
            Some(SELECT_ONE)
        } else if verb == Verb::Paste && self.operation_clipboard.is_none() {
            Some(COPY_FIRST)
        } else if matches!(verb, Verb::Paste | Verb::Duplicate | Verb::MoveToTrash)
            && self.operation_running().is_some()
        {
            Some(OPERATION_RUNNING)
        } else if verb == Verb::Back && !self.can_go_back() {
            Some(NO_EARLIER_FOLDER)
        } else if verb == Verb::Forward && !self.can_go_forward() {
            Some(NO_LATER_FOLDER)
        } else {
            None
        }
    }

    /// Whether `verb` is the sort now in effect, and which way it runs.
    fn command_mark(&self, verb: Verb) -> Option<CommandMark> {
        let sort = self.columns.prefs.sort;
        match verb {
            Verb::SortBy(column) if column == sort.column => Some(match sort.direction {
                SortDirection::Asc => CommandMark::Ascending,
                SortDirection::Desc => CommandMark::Descending,
            }),
            _ => None,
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
                menu_title: command.menu_title,
                on_selection: command.verb.on_selection(),
                in_row_menu: command.verb.in_row_menu(),
                group: command.group,
                mark: self.command_mark(command.verb),
                description: command.description,
                search_text: command.search_text,
                chord: command.verb.key_action().as_ref().and_then(chord),
                unavailable: self.command_unavailable(command.verb, &scope),
                fields: command
                    .verb
                    .field()
                    .map(CommandField::picker_field)
                    .into_iter()
                    .collect(),
            })
            .collect();
        ViewCommands {
            owner: "Explorer",
            scope,
            offers,
        }
    }

    /// `id`'s command, refused when the Explorer moved since `scope` was
    /// captured or the command has nothing to act on.
    fn available_command(
        &self,
        id: &str,
        scope: &ViewCommandScope,
    ) -> Result<&'static ExplorerCommand, String> {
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
        Ok(command)
    }

    /// Whether `run_explorer_command` would accept `args` (stint 1394): the
    /// palette asks before its form closes, so a refusal stays there.
    pub(super) fn check_explorer_command(
        &self,
        id: &str,
        scope: &ViewCommandScope,
        args: &[String],
    ) -> Result<(), String> {
        let command = self.available_command(id, scope)?;
        if command.verb.field().is_some() {
            typed_target(command.verb, scope, args, self.context_root.as_deref())?;
        }
        Ok(())
    }

    /// Tab in `id`'s Path field: the typed path completed to the folders
    /// that match it.
    pub(super) fn complete_explorer_field(
        &self,
        id: &str,
        scope: &ViewCommandScope,
        field: usize,
        values: &[String],
    ) -> Option<String> {
        let command = EXPLORER_COMMANDS.iter().find(|command| command.id == id)?;
        if command.verb.field() != Some(CommandField::Path) || field != 0 {
            return None;
        }
        complete_folder_path(values.first()?, &scope.folder)
    }

    /// Run `id` on the folder and selection captured with it, with the values
    /// its field collected. Keys and commands share the operations, so Move
    /// to Trash opens the same confirmation as Cmd+Backspace.
    pub(super) fn run_explorer_command(
        &mut self,
        id: &str,
        scope: &ViewCommandScope,
        args: &[String],
    ) -> Result<(), String> {
        let command = self.available_command(id, scope)?;
        let title = command.title;
        log::info!(
            "file_browser: command {id} folder='{}' selected={}",
            scope.folder.display(),
            scope.selection.len()
        );
        let paths = scope.selection.clone();
        match command.verb {
            Verb::Copy => self.stage_paths(FileOperation::Copy, paths),
            Verb::Cut => self.stage_paths(FileOperation::Cut, paths),
            Verb::Paste => self.start_paste()?,
            Verb::Duplicate => self.start_duplicate(paths)?,
            Verb::Back => {
                self.go_back();
            }
            Verb::Forward => {
                self.go_forward();
            }
            Verb::CopyPath => self.copy_paths(&paths),
            Verb::MoveToTrash => self.request_move_to_trash(paths),
            Verb::RevealInFinder => {
                for path in paths {
                    self.open_artifact(&path, ArtifactOpenMode::RevealInFinder);
                }
            }
            Verb::OpenWithDefault => {
                for path in paths {
                    self.open_artifact(&path, ArtifactOpenMode::OpenWithDefault);
                }
            }
            Verb::Rename => {
                let target = paths.first().cloned().unwrap_or_default();
                self.select_captured(title, &target)?;
                self.open_rename_modal();
            }
            Verb::ToggleHidden => {
                self.change_prefs(|prefs| prefs.show_hidden = !prefs.show_hidden);
            }
            Verb::ToggleFoldersFirst => {
                self.change_prefs(|prefs| prefs.folders_first = !prefs.folders_first);
            }
            Verb::SortBy(column) => self.change_prefs(|prefs| prefs.toggle_sort(column)),
            Verb::QuickLook => {
                let primary = self.selected_entry().map(|entry| entry.path.clone());
                let target = match primary {
                    Some(path) if paths.contains(&path) => path,
                    _ => paths.first().cloned().unwrap_or_default(),
                };
                self.select_captured(title, &target)?;
                self.dismiss_quick_look();
                self.toggle_quick_look();
            }
            Verb::NewFile | Verb::NewFolder => {
                let target = typed_target(command.verb, scope, args, self.context_root.as_deref())?;
                let folder = command.verb == Verb::NewFolder;
                let outcome = self.create_entry(&target, folder);
                log::info!(
                    "file_browser: command {id} folder='{}' outcome={}",
                    scope.folder.display(),
                    if outcome.is_ok() {
                        "created"
                    } else {
                        "refused"
                    }
                );
                outcome?;
                if !folder {
                    self.open_file(&target);
                }
            }
            Verb::GoToFolder => {
                let target = typed_target(command.verb, scope, args, self.context_root.as_deref())?;
                self.navigate_into(target.clone());
                log::info!(
                    "file_browser: command {id} folder='{}' outcome=went to '{}'",
                    scope.folder.display(),
                    target.display()
                );
            }
            Verb::CdTerminal => self.request_terminal_cd(&scope.folder),
            Verb::FilterFolder if self.deep_search() => self.step_back_search(),
            Verb::FilterFolder => self.open_folder_filter(),
            Verb::SearchDeep => self.widen_search(),
        }
        Ok(())
    }

    /// A key that does what command `id` does: it takes the same path as the
    /// menu entry, on the folder and selection as they are now. When the
    /// command has nothing to act on, the key does nothing.
    pub(super) fn run_key_command(&mut self, id: &str) {
        let scope = ViewCommandScope {
            folder: self.cwd.clone(),
            selection: self.selected_paths(),
        };
        let Some(command) = EXPLORER_COMMANDS.iter().find(|command| command.id == id) else {
            log::error!("file_browser: key bound to unknown command {id}");
            return;
        };
        if let Some(reason) = self.command_unavailable(command.verb, &scope) {
            // Nothing to act on is silent; waiting on a running operation
            // is said, so the key does not look broken.
            if reason == OPERATION_RUNNING {
                self.error = Some(format!("{} is unavailable: {reason}.", command.title));
            }
            return;
        }
        if let Err(err) = self.run_explorer_command(id, &scope, &[]) {
            self.error = Some(err);
        }
    }

    /// Make the captured `target` the selected entry for a command that
    /// acts on the selected entry, refusing when it left the folder.
    fn select_captured(&mut self, title: &str, target: &std::path::Path) -> Result<(), String> {
        self.select_path(target);
        if self.selected_entry().map(|entry| entry.path.as_path()) != Some(target) {
            return Err(format!(
                "{title} is unavailable: {} is no longer in this folder.",
                target.display()
            ));
        }
        Ok(())
    }
}

/// A name typed for a new entry: one non-empty path segment. A file with
/// no extension becomes Markdown (Ian's ruling); a dotfile name such as
/// `.gitignore` is complete as typed.
fn new_entry_name(verb: Verb, typed: &str) -> Result<String, String> {
    let name = typed.trim();
    if name.is_empty() {
        return Err("Type a name.".to_owned());
    }
    if name == "." || name == ".." || name.contains('/') {
        return Err(format!(
            "\"{name}\" is not a name: use one name without \"/\"."
        ));
    }
    let bare = Path::new(name).extension().is_none() && !name.starts_with('.');
    Ok(if verb == Verb::NewFile && bare {
        format!("{name}.md")
    } else {
        name.to_owned()
    })
}

/// `typed` as a path: `~` is the home folder, a relative path starts at
/// `base`.
fn resolve_typed_path(typed: &str, base: &Path) -> PathBuf {
    let home = || dirs::home_dir();
    match typed {
        "~" => home().unwrap_or_else(|| PathBuf::from(typed)),
        _ => match (typed.strip_prefix("~/"), home()) {
            (Some(rest), Some(home)) => home.join(rest),
            _ if Path::new(typed).is_absolute() => PathBuf::from(typed),
            _ => base.join(typed),
        },
    }
}

/// Apply the same root rule as OpenArtifact before creating anything.
pub(super) fn check_write_target(
    context_root: Option<&Path>,
    path: &Path,
    name: &str,
) -> Result<(), String> {
    let Some(root) = context_root else {
        return Ok(());
    };
    let resolved = crate::app::canvas_bindings::canonicalize_existing_prefix(path);
    if crate::app::canvas_bindings::within_canonical_root(root, &resolved) {
        return Ok(());
    }
    log::info!("file_browser: refused {name:?}: {resolved:?} is outside context root {root:?}");
    Err(format!(
        "{name} would be outside this context ({}). Open its folder inside the context first.",
        root.display()
    ))
}

/// What a fielded command's value names, once checked: a free name in the
/// captured folder for New File and New Folder (a taken name, even a
/// dangling link's, is refused), an existing folder for Go to Folder.
fn typed_target(
    verb: Verb,
    scope: &ViewCommandScope,
    args: &[String],
    context_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let typed = args.first().map(String::as_str).unwrap_or_default();
    match verb {
        Verb::NewFile | Verb::NewFolder => {
            let name = new_entry_name(verb, typed)?;
            let path = scope.folder.join(&name);
            check_write_target(context_root, &path, &name)?;
            if std::fs::symlink_metadata(&path).is_ok() {
                let here = scope.folder.file_name().map_or_else(
                    || scope.folder.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                );
                return Err(format!("{name} already exists in {here}."));
            }
            Ok(path)
        }
        Verb::GoToFolder => {
            let typed = typed.trim();
            if typed.is_empty() {
                return Err("Type a folder path.".to_owned());
            }
            let path = resolve_typed_path(typed, &scope.folder);
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => Ok(path),
                Ok(_) => Err(format!("{} is not a folder.", path.display())),
                Err(err) => {
                    log::info!(
                        "file_browser: go to folder found nothing at '{}': {err}",
                        path.display()
                    );
                    Err(format!("No folder at {}.", path.display()))
                }
            }
        }
        _ => Err("This command takes no typed input.".to_owned()),
    }
}

/// Tab completion for a typed folder path: the folders in the typed path's
/// folder that start with its last segment (hidden ones only for a `.`
/// prefix), completed as far as they agree, with `/` after a single match.
/// The typed folder part is kept as written. `None` when nothing adds.
fn complete_folder_path(typed: &str, base: &Path) -> Option<String> {
    if typed == "~" {
        return Some("~/".to_owned());
    }
    let (dir_part, prefix) = match typed.rfind('/') {
        Some(at) => typed.split_at(at + 1),
        None => ("", typed),
    };
    let dir = if dir_part.is_empty() {
        base.to_path_buf()
    } else {
        resolve_typed_path(dir_part, base)
    };
    let read = match std::fs::read_dir(&dir) {
        Ok(read) => read,
        Err(err) => {
            log::info!(
                "file_browser: go to folder cannot complete in '{}': {err}",
                dir.display()
            );
            return None;
        }
    };
    let lower = prefix.to_lowercase();
    let mut names: Vec<String> = read
        .filter_map(Result::ok)
        .filter(|entry| std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| prefix.starts_with('.') || !name.starts_with('.'))
        .filter(|name| name.to_lowercase().starts_with(&lower))
        .collect();
    names.sort();
    let completed = match names.as_slice() {
        [] => return None,
        [only] => format!("{only}/"),
        [first, rest @ ..] => {
            let mut common: String = first.clone();
            for name in rest {
                let shared = common
                    .chars()
                    .zip(name.chars())
                    .take_while(|(a, b)| a == b)
                    .count();
                common = common.chars().take(shared).collect();
            }
            common
        }
    };
    (completed.chars().count() > prefix.chars().count() || completed.ends_with('/'))
        .then(|| format!("{dir_part}{completed}"))
        .filter(|completion| completion != typed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::view_trait::View;
    use plexi_protocol::ArtifactOpenMode;

    /// The `(path, mode)` of every `OpenArtifact` the view queued.
    fn opened(view: &mut FileBrowserView) -> Vec<(String, ArtifactOpenMode)> {
        view.take_pending_commands()
            .into_iter()
            .filter_map(|command| match command {
                crate::app::view_trait::ViewCommand::OpenArtifact { path, mode, .. } => {
                    Some((path, mode))
                }
                _ => None,
            })
            .collect()
    }

    /// Stint 1938 (absorbs 1781): with several entries selected, Reveal in
    /// Finder and Open With Default act on each, not only the primary one.
    #[test]
    fn reveal_and_open_with_default_act_on_every_selected_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["alpha.txt", "bravo.txt", "charlie.txt"] {
            std::fs::write(dir.path().join(name), b"x").expect("write fixture");
        }
        let mut view = FileBrowserView::new(dir.path().to_path_buf());
        view.refresh();
        view.select_all_visible();
        let scope = view.explorer_commands().scope;
        assert_eq!(scope.selection.len(), 3);

        for (id, mode) in [
            (
                "explorer/reveal-in-finder",
                ArtifactOpenMode::RevealInFinder,
            ),
            (
                "explorer/open-with-default",
                ArtifactOpenMode::OpenWithDefault,
            ),
        ] {
            view.run_explorer_command(id, &scope, &[]).expect(id);
            let expected: Vec<_> = scope
                .selection
                .iter()
                .map(|path| (path.to_string_lossy().to_string(), mode))
                .collect();
            assert_eq!(opened(&mut view), expected, "{id}");
        }
    }
}
