use super::user_command_run::{
    spawn_process_step, step_failed, HostStepOutcome, ParkedStep, ReplyStep, StepExit, StepProgram,
    UserCommandRun,
};
use crate::app::PlexiApp;
#[cfg(test)]
use crate::host::keys::palette_commands;
use crate::host::keys::{
    discover_commands, Action as PaletteCommand, CommandArguments, CommandRequirement,
    CommandTarget, DiscoveredCommand,
};
use crate::host::picker_sources::{
    files::{FileHit, FileIndex},
    preview::PreviewLoader,
    usage::PaletteUsage,
};
use crate::ui::{
    hints::{HintBar, HintGroup},
    list::ListRowPips,
    overlay::ModalShell,
    picker::{is_field_input, picker_key},
    scope_switcher::ScopeSwitcher,
    shortcuts::egui_chord_label as shortcut_label,
    style,
};
use plexi_host_model::model::{HostAction, HostEffect};
use plexi_host_model::picker::{
    ActivationInput, InputOrigin, PickerCommand, PickerEffect, PickerId, PickerRow, PreviewStatus,
    RowAction, RowKey, AGENTS_SOURCE, COMMANDS_SOURCE, FILES_SOURCE, PALETTE_STOPS,
};

mod execute;
mod host_steps;
mod input;
mod render;
mod rows;
mod session;
mod sources;
#[cfg(test)]
mod tests;
mod user_commands;

use rows::*;
#[cfg(test)]
use user_commands::*;

enum PaletteEntry {
    Command(DiscoveredCommand, Vec<&'static str>),
    Context {
        target: PaletteFocusTarget,
        name: String,
        workspace_name: String,
        metadata_chips: Vec<&'static str>,
        pane_pips: Option<ListRowPips>,
        search_text: String,
    },
    /// A context persists without a live window. It remains discoverable, but
    /// cannot be restored until something recreates a window for it.
    UnavailableContext {
        name: String,
        search_text: String,
    },
    Note {
        path: std::path::PathBuf,
        title: String,
        preview: String,
        search_text: String,
    },
    /// A downloaded build waiting for a restart. Pinned as the first row;
    /// Enter restarts into it (`PaletteCommand::RestartToUpdate`).
    UpdateReady {
        version: String,
        search_text: String,
    },
}

/// Why a parked context row refuses Enter.
const PARKED_UNAVAILABLE: &str = "Parked · no live window to restore";

/// The Commands stop's row identity: the stable-id half of a picker row key,
/// and the only thing activation resolves from. Display order is never an
/// identity: panes close and agents change state while the palette is open.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CommandRowId {
    Command(PaletteCommand),
    Focus(PaletteFocusTarget),
    Unavailable(String),
    Note(std::path::PathBuf),
    UpdateReady(String),
}

impl CommandRowId {
    fn stable_id(&self) -> String {
        match self {
            CommandRowId::Command(PaletteCommand::RunUserCommand(name, Some(scope))) => {
                format!("run/{}/{name}", scope.as_str())
            }
            CommandRowId::Command(command) => command
                .dynamic_command_id()
                .unwrap_or_else(|| format!("cmd/{}", command.command_id())),
            CommandRowId::Focus(target) => format!(
                "focus/{}/{}/{}",
                target.context_id,
                target.window_id,
                target
                    .pane_id
                    .map_or_else(|| "-".to_string(), |id| id.to_string())
            ),
            CommandRowId::Unavailable(name) => format!("parked/{name}"),
            CommandRowId::Note(path) => format!("note/{}", native_path_key(path)),
            CommandRowId::UpdateReady(version) => format!("update/{version}"),
        }
    }

    fn key(&self) -> RowKey {
        RowKey::new(COMMANDS_SOURCE, &self.stable_id())
    }

    /// The row's one action: what Enter and a click run.
    fn action(&self) -> RowAction {
        match self {
            CommandRowId::Command(PaletteCommand::LaunchApp(..)) | CommandRowId::Note(_) => {
                RowAction {
                    id: "open",
                    label: "open",
                    chord: Some("Enter"),
                }
            }
            CommandRowId::Command(PaletteCommand::RunUserCommand(..))
            | CommandRowId::Command(PaletteCommand::RunViewCommand(..))
            | CommandRowId::UpdateReady(_) => RowAction {
                id: "run",
                label: "run",
                chord: Some("Enter"),
            },
            CommandRowId::Command(command) => RowAction {
                id: "run",
                label: match command.palette_entry().map(|entry| entry.arguments) {
                    Some(CommandArguments::Text(_) | CommandArguments::Picker(_)) => "Open form",
                    _ => "Run",
                },
                chord: Some("Enter"),
            },
            CommandRowId::Focus(_) | CommandRowId::Unavailable(_) => RowAction {
                id: "focus",
                label: "focus",
                chord: Some("Enter"),
            },
        }
    }

    fn assignable_command(&self) -> Option<&PaletteCommand> {
        match self {
            Self::Command(command) if command.palette_entry().is_some() => Some(command),
            Self::UpdateReady(_) => Some(&PaletteCommand::RestartToUpdate),
            _ => None,
        }
    }

    fn registered_command(&self) -> Option<&PaletteCommand> {
        match self {
            Self::Command(command) => Some(command),
            Self::UpdateReady(_) => Some(&PaletteCommand::RestartToUpdate),
            _ => None,
        }
    }
}

/// A collision-free spelling of a native path for a row key: the tagged hex
/// of its Unix bytes or Windows wide units. Display text is lossy for
/// non-UTF-8 names, so it is never an identity; labels and search keep it.
fn native_path_key(path: &std::path::Path) -> String {
    use std::fmt::Write;
    let mut key = String::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        key.push_str("u:");
        for byte in path.as_os_str().as_bytes() {
            let _ = write!(key, "{byte:02x}");
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        key.push_str("w:");
        for unit in path.as_os_str().encode_wide() {
            let _ = write!(key, "{unit:04x}");
        }
    }
    key
}

/// What a palette row runs: a Commands row, or a file of the Files stop.
#[derive(Clone, Debug, PartialEq)]
enum PaletteTarget {
    Command(CommandRowId),
    AssignShortcut(PaletteCommand),
    File(std::path::PathBuf),
}

const OPEN_FILE: RowAction = RowAction {
    id: "open",
    label: "open",
    chord: Some("Enter"),
};

const RESET_RANKING: RowAction = RowAction {
    id: "reset_ranking",
    label: "Reset ranking",
    chord: None,
};

const ASSIGN_SHORTCUT: RowAction = RowAction {
    id: "assign_shortcut",
    label: "Assign shortcut in config",
    chord: None,
};

fn command_targets(
    targets: std::collections::HashMap<RowKey, CommandRowId>,
) -> std::collections::HashMap<RowKey, PaletteTarget> {
    targets
        .into_iter()
        .map(|(key, id)| (key, PaletteTarget::Command(id)))
        .collect()
}

/// What the open form asked its row's runner, waiting for `App::logic`.
#[derive(Debug)]
enum FormRequest {
    Check {
        row: RowKey,
        generation: u64,
        values: Vec<String>,
    },
    Complete {
        row: RowKey,
        generation: u64,
        field: usize,
        values: Vec<String>,
    },
}

/// One answer of the open stop's source: its rows' pane pips and the owned
/// target behind every row key, installed together with the rows of
/// `generation`. Activation takes its target from here before close cleanup
/// drops the answer.
pub(crate) struct PaletteAnswer {
    generation: u64,
    pips: std::collections::HashMap<RowKey, ListRowPips>,
    targets: std::collections::HashMap<RowKey, PaletteTarget>,
    agent_targets: std::collections::HashMap<RowKey, crate::app::palette_agents::AgentTarget>,
}

/// The palette's background sources: the Files index, the preview loader
/// and the usage history. Started on first use and kept across sessions, so
/// the next open answers from the cached index while a fresh walk runs.
#[derive(Default)]
pub(crate) struct PaletteSources {
    invocation: Option<PaletteInvocation>,
    /// What opened this session: a chord-opened form refuses in its own words.
    opener: PaletteOpener,
    /// View commands and the view instances (and selections) captured by the first Commands answer.
    view_commands: Option<Vec<DiscoveredCommand>>,
    queued_binding_edit: Option<PaletteCommand>,
    /// The open form's check or Tab completion, answered from `App::logic`
    /// because a view's answer reads the disk (stint 1394).
    form_request: Option<FormRequest>,
    pub(crate) files: Option<FileIndex>,
    /// The context root this session's Files stop lists, fixed at its first
    /// Files query.
    root: Option<std::path::PathBuf>,
    /// The generation last asked of the Files source.
    asked: Option<u64>,
    preview: Option<PreviewLoader>,
    /// The uploaded image of the selected row's preview.
    texture: Option<(RowKey, egui::TextureHandle)>,
    pub(crate) usage: PaletteUsage,
    /// Files activated this pass, with the target captured on palette open:
    /// opened from `App::logic`, never from the pass that activated them.
    queued_opens: Vec<(std::path::PathBuf, PaletteInvocation)>,
    /// Opens whose disk reads run on a worker, with their anchor pane.
    preparing: Vec<(
        PaletteInvocation,
        std::sync::mpsc::Receiver<crate::app::file_open::PreparedOpen>,
    )>,
}

/// A Files answer's hit as a picker row.
fn file_row(hit: FileHit) -> PickerRow {
    let parent = hit
        .rel_path
        .strip_suffix(hit.file_name.as_str())
        .unwrap_or("")
        .trim_end_matches('/')
        .to_owned();
    PickerRow {
        key: hit.key,
        title: hit.file_name,
        secondary: parent,
        chips: Vec::new(),
        group: "",
        group_rank: 0,
        score: hit.score,
        file_match: hit.file_match,
        pinned: false,
        unavailable: None,
        actions: vec![OPEN_FILE, RESET_RANKING],
        attention: None,
        inline_preview: None,
        usage: hit.usage,
        modified: hit.modified,
        preview: Some(hit.preview),
        fields: Vec::new(),
    }
}

/// Stable navigation identity carried from collection through execution. Window
/// ordering is display policy, never an address: a row must survive a sort or
/// another window closing while the palette is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PaletteFocusTarget {
    pub(crate) context_id: u64,
    pub(crate) window_id: u64,
    pub(crate) pane_id: Option<u64>,
}

/// What opened a palette session. A form a key chord opened has no palette
/// behind it, so its refusal tells the person to press the chord again.
#[derive(Default)]
pub(crate) enum PaletteOpener {
    /// Cmd+P or a menu.
    #[default]
    Palette,
    /// A `[keys]` chord on a saved command with arguments (stint 1958): the
    /// command bound, at the chord, to everything it was opened for. Submit
    /// fills in its arguments and runs exactly this, or refuses.
    Chord(Box<PendingUserCommand>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaletteInvocation {
    pub(crate) focus: PaletteFocusTarget,
    pub(crate) selection: Option<plexi_host_model::model::PaneSelection>,
    pub(crate) context_root: std::path::PathBuf,
    pub(crate) commands_workspace: Option<std::path::PathBuf>,
    pub(crate) config_workspace: Option<std::path::PathBuf>,
}

/// Why a queued saved command did not start.
enum UserCommandRefusal {
    /// No command of its name resolves in its scope, or its window is gone.
    NotDefined,
    /// A chord-opened form's bound definition is gone or changed.
    DefinitionChanged,
}

/// Saved command execution is serviced by logic, preserving step order and
/// failure handling while keeping admission I/O out of UI dispatch.
#[derive(Clone)]
pub(crate) struct PendingUserCommand {
    pub(super) name: String,
    expected_scope: Option<crate::cli::UserCommandScope>,
    /// The pane, window and context the command was invoked on, captured
    /// once; every later step acts for it and never for current focus.
    invocation: PaletteInvocation,
    source_tile: Option<egui_tiles::TileId>,
    /// The input that ran it: who its agent launches act for.
    input: InputOrigin,
    /// `$1`..`$N` for its steps, collected by the palette's fields.
    pub(super) args: Vec<String>,
    /// The definition a key chord's form was opened for, resolved from
    /// `invocation.commands_workspace` in `expected_scope`. Set only on a
    /// chord-opened form's command: it runs only while that is still the
    /// definition, never a same-named one from another scope.
    definition: Option<crate::cli::ResolvedUserCommand>,
}

#[cfg(test)]
impl PlexiApp {
    pub(crate) fn palette_selected_key(&self) -> Option<String> {
        self.host
            .picker(PickerId::Palette)
            .and_then(|picker| picker.selected())
            .map(|key| key.as_str().to_owned())
    }

    pub(crate) fn palette_selected_index(&self) -> Option<usize> {
        let picker = self.host.picker(PickerId::Palette)?;
        let key = picker.selected()?;
        picker.rows().iter().position(|row| row.key == *key)
    }

    /// Replace the field's text as typing would, for tests that set a
    /// query directly.
    #[cfg(test)]
    pub(crate) fn set_palette_query(&mut self, query: &str) {
        self.palette_input.draft = query.to_owned();
        self.apply_palette_command(PickerCommand::QueryEdited(query.to_owned()));
    }
}

/// One palette row per pane — the unpacked view shown for the active context
/// (and for query-pierced matches in collapsed contexts). Spatial order across
/// the context's windows, matching the pip strip on the collapsed `ctx` row.
struct PaneRow {
    window_id: u64,
    pane_id: u64,
    name: String,
    chip: &'static str,
    pips: ListRowPips,
    recency_rank: usize,
    spatial_idx: usize,
}

/// The palette's query field.
fn palette_field_id() -> egui::Id {
    egui::Id::new("palette_search")
}

#[cfg(test)]
fn test_app_row_id(id: &str) -> CommandRowId {
    CommandRowId::Command(PaletteCommand::LaunchApp(
        id.into(),
        crate::app::registry::RegistrySource::Global,
    ))
}

/// Test-only observation of the palette's production path: which rows ran,
/// in order, and how often the Commands source answered. Per test thread.
#[cfg(test)]
pub(crate) mod palette_test_log {
    use plexi_host_model::picker::RowKey;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static ACTIVATED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static SOURCE_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn activated(key: RowKey) {
        ACTIVATED.with(|log| log.borrow_mut().push(key.as_str().to_owned()));
    }

    pub(super) fn source_called() {
        SOURCE_CALLS.with(|calls| calls.set(calls.get() + 1));
    }

    /// The row keys run since the last take, in activation order.
    pub(crate) fn take_activations() -> Vec<String> {
        ACTIVATED.with(|log| std::mem::take(&mut *log.borrow_mut()))
    }

    /// Commands-source answers since the last take.
    pub(crate) fn take_source_calls() -> usize {
        SOURCE_CALLS.with(|calls| calls.replace(0))
    }

    /// A script answering the palette's query in `App::logic` instead of the
    /// Commands source: given the current generation and query, the
    /// generation answered, the row view ids and `done`; `None` answers
    /// nothing this pass.
    pub(crate) type Script = Box<dyn FnMut(u64, &str) -> Option<(u64, Vec<String>, bool)>>;

    thread_local! {
        static SCRIPT: RefCell<Option<Script>> = const { RefCell::new(None) };
    }

    pub(crate) fn set_script(script: Option<Script>) {
        SCRIPT.with(|slot| *slot.borrow_mut() = script);
    }

    /// `None` when unscripted; otherwise this pass's scripted answer.
    pub(super) fn scripted_answer(
        generation: u64,
        query: &str,
    ) -> Option<Option<(u64, Vec<String>, bool)>> {
        SCRIPT.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .map(|script| script(generation, query))
        })
    }
}
