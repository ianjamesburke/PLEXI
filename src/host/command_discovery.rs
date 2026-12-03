use super::{palette_commands, Action, PaletteCommandEntry};
use crate::app::registry::{InstalledPlugin, PluginRegistry, RegistrySource};
use crate::cli::{ResolvedUserCommand, UserCommandScope};
use crate::host::pane::ViewIncarnation;
use plexi_host_model::picker::PickerField;
use std::{borrow::Cow, path::Path};

/// Search metadata paired with the action that the shared dispatcher runs.
#[derive(Clone)]
pub(crate) struct DiscoveredCommand {
    pub action: Action,
    pub name: Cow<'static, str>,
    pub description: Cow<'static, str>,
    pub search_text: Cow<'static, str>,
    /// The chord a view binds this command to, for commands the host
    /// keybindings do not own (a view's own keys).
    pub chord: Option<(egui::Modifiers, egui::Key)>,
    /// Why the captured target cannot run it; the row stays searchable.
    pub unavailable: Option<&'static str>,
    /// The shorter label a view's own menu shows, where the palette needs
    /// the longer `name` to read apart from host commands ("Rename" for
    /// "Rename file").
    pub menu_name: Option<Cow<'static, str>>,
    /// The submenu a view's own menus fold this command into; the palette
    /// still lists it on its own.
    pub group: Option<&'static str>,
    /// The state a menu row shows beside the title.
    pub mark: Option<CommandMark>,
    /// Acts on the selected items; a menu lists the commands that do not
    /// (the folder's) before those that do.
    pub on_selection: bool,
    /// The arguments the palette collects before running it.
    pub fields: Vec<PickerField>,
}

/// The state of a command that is on, such as the active sort, shown as a
/// check mark and the direction it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandMark {
    Ascending,
    Descending,
}

impl From<&'static PaletteCommandEntry> for DiscoveredCommand {
    fn from(entry: &'static PaletteCommandEntry) -> Self {
        Self {
            action: entry.command.clone(),
            name: entry.name.into(),
            description: entry.description.into(),
            search_text: entry.search_text.into(),
            chord: None,
            unavailable: None,
            menu_name: None,
            group: None,
            mark: None,
            on_selection: false,
            fields: Vec::new(),
        }
    }
}

impl DiscoveredCommand {
    fn launch_app(app: &InstalledPlugin, workspace: Option<&Path>) -> Option<Self> {
        if app.source != RegistrySource::Global && app.workspace_root.as_deref() != workspace {
            return None;
        }
        let manifest = &app.manifest;
        Some(Self {
            action: Action::LaunchApp(manifest.id.clone(), app.source),
            name: manifest.name.clone().into(),
            description: manifest.description.clone().into(),
            search_text: format!("{} {} {}", manifest.name, manifest.id, manifest.description)
                .to_lowercase()
                .into(),
            chord: None,
            unavailable: None,
            menu_name: None,
            group: None,
            mark: None,
            on_selection: false,
            fields: Vec::new(),
        })
    }

    pub(crate) fn saved_command(command: &ResolvedUserCommand) -> Self {
        let description = match (&command.description, &command.run) {
            (Some(description), _) => description.clone(),
            (None, Some(run)) => run.clone(),
            (None, None) if !command.steps.is_empty() => format!("{} steps", command.steps.len()),
            (None, None) => "global script".to_string(),
        };
        let aliases = match command.scope {
            UserCommandScope::Workspace => "workspace ws",
            UserCommandScope::Global => "global script",
        };
        Self {
            action: Action::RunUserCommand(command.name.clone(), Some(command.scope)),
            name: command.name.clone().into(),
            search_text: format!("{} {description} run {aliases}", command.name)
                .to_lowercase()
                .into(),
            description: description.into(),
            chord: None,
            unavailable: None,
            menu_name: None,
            group: None,
            mark: None,
            on_selection: false,
            fields: command.args.iter().map(PickerField::text).collect(),
        }
    }
}

/// A command bound to the open view that will run it: captured when a
/// palette or menu opens, carried into dispatch and revalidated there, so a
/// closed or replaced view refuses instead of retargeting (stint 1937).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewCommandTarget {
    /// The command id within its owner: a manifest command id, or a built-in
    /// view's id such as `explorer/copy`.
    pub(crate) command: String,
    pub(crate) pane_id: u64,
    pub(crate) incarnation: ViewIncarnation,
    pub(crate) kind: ViewCommandKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ViewCommandKind {
    /// A plugin's `[[contributes.commands]]` handler.
    Plugin {
        handler: String,
        plugin: String,
        plugin_name: String,
    },
    /// A built-in view's command, with what it acts on.
    Builtin {
        /// The view's name in a refusal: "its Explorer closed".
        owner: &'static str,
        title: &'static str,
        scope: ViewCommandScope,
    },
}

impl ViewCommandTarget {
    /// The registry id: `plugin/<manifest id>` or the built-in id itself.
    pub(crate) fn command_id(&self) -> String {
        match self.kind {
            ViewCommandKind::Plugin { .. } => format!("plugin/{}", self.command),
            ViewCommandKind::Builtin { .. } => self.command.clone(),
        }
    }
}

/// What a built-in view's command acts on, captured with the command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewCommandScope {
    pub(crate) folder: std::path::PathBuf,
    pub(crate) selection: Vec<std::path::PathBuf>,
}

/// Which of a view's commands a list wants (stint 1938).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewCommandSet {
    /// Every command: Cmd+P and a view's Actions menu.
    All,
    /// Only those that act on the selected items: the menu on an item.
    Selection,
}

impl ViewCommandSet {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Selection => "selection",
        }
    }
}

/// One command a built-in view offers for its current state.
pub(crate) struct ViewCommandOffer {
    pub id: &'static str,
    /// The palette title.
    pub title: &'static str,
    /// The label in the view's own menus.
    pub menu_title: &'static str,
    /// Acts on the selected items.
    pub on_selection: bool,
    /// The item menu lists it: the selection's commands, and any folder
    /// command a view wants at hand there.
    pub in_row_menu: bool,
    /// The submenu a view's menus fold it into.
    pub group: Option<&'static str>,
    pub mark: Option<CommandMark>,
    pub description: &'static str,
    pub search_text: &'static str,
    pub chord: Option<(egui::Modifiers, egui::Key)>,
    pub unavailable: Option<&'static str>,
    /// The typed input it collects in the palette's fields before it runs
    /// (stint 1394); empty runs at once.
    pub fields: Vec<PickerField>,
}

/// A built-in view's commands for its current state.
pub(crate) struct ViewCommands {
    /// The view's name for a person: "Explorer".
    pub owner: &'static str,
    pub scope: ViewCommandScope,
    pub offers: Vec<ViewCommandOffer>,
}

/// The commands in `set` a built-in view offers, bound to that view and the
/// scope it reported.
pub(crate) fn builtin_view_commands(
    commands: ViewCommands,
    pane_id: u64,
    incarnation: ViewIncarnation,
    set: ViewCommandSet,
) -> Vec<DiscoveredCommand> {
    let ViewCommands {
        owner,
        scope,
        offers,
    } = commands;
    offers
        .into_iter()
        .filter(|offer| set == ViewCommandSet::All || offer.in_row_menu)
        .map(|offer| DiscoveredCommand {
            action: Action::RunViewCommand(ViewCommandTarget {
                command: offer.id.to_owned(),
                pane_id,
                incarnation,
                kind: ViewCommandKind::Builtin {
                    owner,
                    title: offer.title,
                    scope: scope.clone(),
                },
            }),
            name: offer.title.into(),
            description: offer.description.into(),
            search_text: offer.search_text.into(),
            chord: offer.chord,
            unavailable: offer.unavailable,
            menu_name: (offer.menu_title != offer.title).then_some(offer.menu_title.into()),
            group: offer.group,
            mark: offer.mark,
            on_selection: offer.on_selection,
            fields: offer.fields,
        })
        .collect()
}

/// The manifest commands `plugin` offers through its open view `pane_id`.
/// The row shows the command ID with the owner plugin's name.
pub(crate) fn plugin_view_commands(
    plugin: &InstalledPlugin,
    pane_id: u64,
    incarnation: ViewIncarnation,
) -> impl Iterator<Item = DiscoveredCommand> + '_ {
    let owner = &plugin.manifest;
    plugin
        .contributes
        .commands
        .iter()
        .map(move |command| DiscoveredCommand {
            action: Action::RunViewCommand(ViewCommandTarget {
                command: command.id.clone(),
                pane_id,
                incarnation,
                kind: ViewCommandKind::Plugin {
                    handler: command.handler.clone(),
                    plugin: owner.id.clone(),
                    plugin_name: owner.name.clone(),
                },
            }),
            name: command.id.clone().into(),
            description: owner.name.clone().into(),
            search_text: format!("{} {} {}", command.id, owner.name, owner.id)
                .to_lowercase()
                .into(),
            chord: None,
            unavailable: None,
            menu_name: None,
            group: None,
            mark: None,
            on_selection: false,
            fields: Vec::new(),
        })
}

pub(crate) fn discover_commands<'a>(
    apps: &'a PluginRegistry,
    workspace: Option<&'a Path>,
    saved: &'a [ResolvedUserCommand],
) -> impl Iterator<Item = DiscoveredCommand> + 'a {
    // Keep the original declaration order within each palette section.
    apps.list()
        .into_iter()
        .filter_map(move |app| DiscoveredCommand::launch_app(app, workspace))
        .chain(palette_commands().map(DiscoveredCommand::from))
        .chain(saved.iter().map(DiscoveredCommand::saved_command))
}
