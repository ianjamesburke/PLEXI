mod commands;
mod history;
pub(crate) mod helpers;
mod icons;
mod jobs;
mod listing;
mod preview;
mod task;
pub mod intent;
#[cfg(test)]
mod split_tests;
#[cfg(test)]
mod state_tests;
#[cfg(test)]
mod worker_tests;

/// Re-exported so the host open resolver (`plugin::canvas_bindings`) can use the
/// same media classification the File Explorer does (#2283).
pub(crate) use helpers::MediaKind;
pub use helpers::{ColumnId, Entry, ExplorerPrefs, SortDirection};
pub use intent::{
    parse_file_explorer_intent, rank_file_explorer_candidates, CandidateResolution,
    FileExplorerContext, FileExplorerIntent, PaletteCandidate,
};

use crate::app::view_trait::{View, ViewCommand, ViewRenderContext};
use crate::host::keys::ViewCommandSet;
use plexi_protocol::ArtifactOpenMode;
use crate::ui::hints::{HintBar, HintGroup};
use crate::ui::list;
use crate::ui::overlay::ModalShell;
use crate::ui::style;
use crate::ui::text_field::TextField;
use crate::ui::theme::Colors;
use egui::{Color32, Stroke, StrokeKind};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use helpers::{
    format_modified, format_size, is_text_preview_candidate, sort_entries,
    ColumnConfig, ColumnModel, DirStats, TextPreview,
};
use icons::paint_entry_icon;
use jobs::{FileJob, JobKind, JobOutcome};
use listing::Listing;
use task::BackgroundTask;

const DETAILS_TABLE_MIN_WIDTH: f32 = 560.0;
const INSPECTOR_MIN_WIDTH: f32 = 920.0;
const DETAILS_HEADER_H: f32 = style::TABLE_HEADER_H;
const DETAILS_ROW_H: f32 = style::LIST_ROW_DENSE_H;
const FONT_SIZE_DEFAULT: f32 = style::TEXT_HINT;
const FONT_SIZE_MIN: f32 = 9.0;
const FONT_SIZE_MAX: f32 = 32.0;
// Total footer reservation subtracted from the body scroll area: SPACE_XS
// gap + separator + the status row + item spacing. Must cover everything
// draw_status_bar allocates or the footer collides with the list rows.
const STATUS_BAR_H: f32 = 44.0;
// Height of the single status row inside that reservation.
const STATUS_BAR_ROW_H: f32 = 28.0;
const INSPECTOR_DEFAULT_WIDTH: f32 = 280.0;
const INSPECTOR_MIN_PANEL_WIDTH: f32 = 220.0;
const INSPECTOR_SPLITTER_W: f32 = 7.0;
const QUICK_LOOK_TEXT_LINES: usize = 24;
const PALETTE_MAX_VISIBLE_CANDIDATES: usize = 5;
const VIEW_LABEL: &str = "View \u{2304}";
const ACTIONS_LABEL: &str = "Actions \u{2304}";
/// Codicons `arrow-left` and `arrow-right` from the bundled Nerd Font.
const BACK_GLYPH: &str = "\u{ea9b}";
const FORWARD_GLYPH: &str = "\u{ea9c}";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Search,
    Palette,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileBrowserAction {
    SelectNext,
    SelectPrev,
    SelectFirst,
    SelectLast,
    PageDown,
    PageUp,
    Activate,
    NavigateUp,
    Backspace,
    Escape,
    EnterSearch,
    EnterPaletteSlash,
    TabComplete,
    ToggleQuickLook,
    ToggleHidden,
    SelectAll,
    Rename,
    Copy,
    CopyPath,
    Cut,
    Paste,
    MoveToTrash,
    Duplicate,
    Back,
    Forward,
    AppendText(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileOperation {
    Copy,
    Cut,
}

#[derive(Debug, Clone)]
struct FileOperationClipboard {
    operation: FileOperation,
    paths: Vec<PathBuf>,
}

/// Paint `texture` centered in `slot`, scaled down to fit without cropping or
/// distortion. Never scales up: a small image sits at its native size in the
/// middle of the slot rather than turning into a blurry stretch.
fn paint_fitted_texture(painter: &egui::Painter, slot: egui::Rect, texture: &egui::TextureHandle) {
    let tex_size = egui::vec2(texture.size()[0] as f32, texture.size()[1] as f32);
    let scale = (slot.width() / tex_size.x)
        .min(slot.height() / tex_size.y)
        .min(1.0);
    let image_rect = egui::Rect::from_center_size(slot.center(), tex_size * scale.max(0.01));
    painter.image(
        texture.id(),
        image_rect,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        Color32::WHITE,
    );
}

#[derive(Debug, Clone)]
enum PendingFileOperation {
    MoveToTrash { paths: Vec<PathBuf> },
}

fn key_pressed_no_repeat(input: &crate::app::input_router::PlexiInput, key: egui::Key) -> bool {
    input.events().iter().any(
        |e| matches!(e, egui::Event::Key { key: k, pressed: true, repeat: false, .. } if *k == key),
    )
}

fn cmd_key_pressed_no_repeat(
    input: &crate::app::input_router::PlexiInput,
    key: egui::Key,
    shift: bool,
) -> bool {
    input.events().iter().any(|e| {
        matches!(
            e,
            egui::Event::Key {
                key: k,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } if *k == key
                && (modifiers.command || input.modifiers().command)
                && (modifiers.shift || input.modifiers().shift) == shift
        )
    })
}

/// A Ctrl chord (no Cmd, Shift or Alt). On macOS Ctrl is its own modifier, so
/// Cmd+[ and Cmd+] stay the host's tab chords.
fn ctrl_key_pressed_no_repeat(
    input: &crate::app::input_router::PlexiInput,
    key: egui::Key,
) -> bool {
    input.events().iter().any(|e| {
        matches!(
            e,
            egui::Event::Key {
                key: k,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } if *k == key
                && (modifiers.ctrl || input.modifiers().ctrl)
                && !(modifiers.command || input.modifiers().command)
                && !(modifiers.shift || input.modifiers().shift)
                && !(modifiers.alt || input.modifiers().alt)
        )
    })
}

// text_entry_active (search or palette) gates the bare keys so that
// j/k/slash/space fall through to AppendText instead of firing navigation or
// action commands while the user is typing a query. Arrow keys, Enter and
// Escape always work; Backspace only edits typed text.
fn classify_key(
    input: &crate::app::input_router::PlexiInput,
    text_entry_active: bool,
) -> Option<FileBrowserAction> {
    if let Some(row) = EXPLORER_KEYS
        .iter()
        .find(|row| row.matches(input, text_entry_active))
    {
        return Some(row.action.clone());
    }
    let mut text = String::new();
    for event in input.events() {
        match event {
            egui::Event::Text(t) => text.push_str(t),
            egui::Event::Paste(p) if text_entry_active => text.push_str(p),
            _ => {}
        }
    }
    if !text.is_empty() {
        return Some(FileBrowserAction::AppendText(text));
    }
    None
}

/// Which modifiers a row accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyMods {
    /// Cmd held; Shift held exactly when `shift`.
    Cmd { shift: bool },
    /// Ctrl held, with no Cmd, Shift or Alt.
    Ctrl,
    /// No modifier held.
    Bare,
    /// Anything but Cmd.
    NoCmd,
    /// Any modifiers.
    Any,
}

/// When a row applies. While typing (search or palette), bare keys fall
/// through to the query instead of firing navigation or actions; arrows,
/// Enter and Escape always work. While browsing, every letter except j and k
/// starts the filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyMode {
    Always,
    Browsing,
    Typing,
}

/// The clipboard event that also delivers a Cmd+C/X/V row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipEvent {
    Copy,
    Cut,
    Paste,
}

/// One Explorer key binding. [`EXPLORER_KEYS`] is the single source for both
/// [`classify_key`] and the shortcuts sheet (stint 1555), so the sheet cannot
/// drift from the key handling.
pub(crate) struct ExplorerKey {
    action: FileBrowserAction,
    key: egui::Key,
    mods: KeyMods,
    mode: KeyMode,
    /// Held keys repeat (scrolling); everything else fires once per press.
    repeats: bool,
    clip: Option<ClipEvent>,
    /// What the sheet says the key does.
    pub(crate) label: &'static str,
}

impl ExplorerKey {
    const fn new(
        action: FileBrowserAction,
        key: egui::Key,
        mods: KeyMods,
        mode: KeyMode,
        label: &'static str,
    ) -> Self {
        Self {
            action,
            key,
            mods,
            mode,
            repeats: false,
            clip: None,
            label,
        }
    }

    const fn repeating(mut self) -> Self {
        self.repeats = true;
        self
    }

    const fn or_clipboard(mut self, clip: ClipEvent) -> Self {
        self.clip = Some(clip);
        self
    }

    fn matches(&self, input: &crate::app::input_router::PlexiInput, typing: bool) -> bool {
        let mode_ok = match self.mode {
            KeyMode::Always => true,
            KeyMode::Browsing => !typing,
            KeyMode::Typing => typing,
        };
        if !mode_ok {
            return false;
        }
        let held = input.modifiers();
        let pressed = match self.mods {
            KeyMods::Cmd { shift } => cmd_key_pressed_no_repeat(input, self.key, shift),
            KeyMods::Ctrl => ctrl_key_pressed_no_repeat(input, self.key),
            mods => {
                let mods_ok = match mods {
                    KeyMods::Bare => !held.any(),
                    KeyMods::NoCmd => !held.command,
                    _ => true,
                };
                mods_ok
                    && if self.repeats {
                        input.key_pressed(self.key)
                    } else {
                        key_pressed_no_repeat(input, self.key)
                    }
            }
        };
        pressed
            || self.clip.is_some_and(|clip| {
                !held.shift
                    && input.events().iter().any(|e| match clip {
                        ClipEvent::Copy => matches!(e, egui::Event::Copy),
                        ClipEvent::Cut => matches!(e, egui::Event::Cut),
                        ClipEvent::Paste => matches!(e, egui::Event::Paste(_)),
                    })
            })
    }

    /// The chips the shortcuts sheet draws for this row.
    pub(crate) fn chips(&self) -> Vec<&'static str> {
        let mut chips = Vec::new();
        match self.mods {
            KeyMods::Cmd { shift } => {
                chips.push("cmd");
                if shift {
                    chips.push("shift");
                }
            }
            KeyMods::Ctrl => chips.push("ctrl"),
            KeyMods::Bare | KeyMods::NoCmd | KeyMods::Any => {}
        }
        chips.push(key_chip(self.key));
        chips
    }
}

fn key_chip(key: egui::Key) -> &'static str {
    use egui::Key as K;
    match key {
        K::ArrowDown => "down",
        K::ArrowUp => "up",
        K::ArrowLeft => "left",
        K::ArrowRight => "right",
        K::Enter => "enter",
        K::Escape => "escape",
        K::Backspace => "backspace",
        K::Tab => "tab",
        K::Space => "space",
        K::Home => "Home",
        K::End => "End",
        K::PageUp => "PgUp",
        K::PageDown => "PgDn",
        other => other.symbol_or_name(),
    }
}

const fn cmd(shift: bool) -> KeyMods {
    KeyMods::Cmd { shift }
}

/// Every Explorer key. The first matching row wins, so order matters (Cmd+Backspace
/// before Backspace, Cmd+Shift+C before Cmd+C).
pub(crate) const EXPLORER_KEYS: &[ExplorerKey] = {
    use FileBrowserAction as A;
    use KeyMode::{Always, Browsing, Typing};
    use KeyMods::{Any, Bare, Ctrl, NoCmd};
    &[
        ExplorerKey::new(
            A::ToggleHidden,
            egui::Key::Period,
            cmd(true),
            Always,
            "Show / hide hidden files",
        ),
        ExplorerKey::new(A::CopyPath, egui::Key::C, cmd(true), Browsing, "Copy path"),
        ExplorerKey::new(
            A::SelectAll,
            egui::Key::A,
            cmd(false),
            Browsing,
            "Select all",
        ),
        ExplorerKey::new(A::EnterSearch, egui::Key::F, cmd(false), Always, "Search"),
        ExplorerKey::new(A::Rename, egui::Key::F2, Bare, Browsing, "Rename"),
        ExplorerKey::new(A::Duplicate, egui::Key::D, Ctrl, Browsing, "Duplicate"),
        ExplorerKey::new(A::Back, egui::Key::OpenBracket, Ctrl, Browsing, "Back"),
        ExplorerKey::new(
            A::Forward,
            egui::Key::CloseBracket,
            Ctrl,
            Browsing,
            "Forward",
        ),
        ExplorerKey::new(A::Copy, egui::Key::C, cmd(false), Browsing, "Copy")
            .or_clipboard(ClipEvent::Copy),
        ExplorerKey::new(A::Cut, egui::Key::X, cmd(false), Browsing, "Cut")
            .or_clipboard(ClipEvent::Cut),
        ExplorerKey::new(A::Paste, egui::Key::V, cmd(false), Browsing, "Paste")
            .or_clipboard(ClipEvent::Paste),
        ExplorerKey::new(
            A::MoveToTrash,
            egui::Key::Backspace,
            cmd(false),
            Browsing,
            "Move to Trash",
        ),
        ExplorerKey::new(A::Escape, egui::Key::Escape, Any, Always, "Back"),
        ExplorerKey::new(
            A::TabComplete,
            egui::Key::Tab,
            Bare,
            Typing,
            "Complete path",
        ),
        ExplorerKey::new(
            A::Backspace,
            egui::Key::Backspace,
            Any,
            Typing,
            "Delete character",
        ),
        ExplorerKey::new(
            A::SelectNext,
            egui::Key::ArrowDown,
            Any,
            Always,
            "Next item",
        )
        .repeating(),
        ExplorerKey::new(A::SelectNext, egui::Key::J, Bare, Browsing, "Next item").repeating(),
        ExplorerKey::new(
            A::SelectPrev,
            egui::Key::ArrowUp,
            Any,
            Always,
            "Previous item",
        )
        .repeating(),
        ExplorerKey::new(A::SelectPrev, egui::Key::K, Bare, Browsing, "Previous item").repeating(),
        ExplorerKey::new(A::SelectFirst, egui::Key::Home, Any, Always, "First item").repeating(),
        ExplorerKey::new(A::SelectLast, egui::Key::End, Any, Always, "Last item").repeating(),
        ExplorerKey::new(A::PageDown, egui::Key::PageDown, Any, Always, "Page down").repeating(),
        ExplorerKey::new(A::PageUp, egui::Key::PageUp, Any, Always, "Page up").repeating(),
        ExplorerKey::new(A::Activate, egui::Key::Enter, NoCmd, Always, "Open"),
        ExplorerKey::new(A::Activate, egui::Key::ArrowRight, NoCmd, Browsing, "Open"),
        ExplorerKey::new(
            A::NavigateUp,
            egui::Key::ArrowLeft,
            NoCmd,
            Browsing,
            "Up a folder",
        ),
        ExplorerKey::new(
            A::EnterPaletteSlash,
            egui::Key::Slash,
            NoCmd,
            Browsing,
            "Actions",
        ),
        ExplorerKey::new(
            A::ToggleQuickLook,
            egui::Key::Space,
            Bare,
            Browsing,
            "Quick Look",
        ),
    ]
};

/// The footer's hints while browsing, least important first (the front drops
/// when the pane is narrow). Each shows its action's first `EXPLORER_KEYS` row.
const BROWSING_HINTS: &[(FileBrowserAction, &str)] = &[
    (FileBrowserAction::EnterPaletteSlash, "actions"),
    (FileBrowserAction::ToggleQuickLook, "quick look"),
    (FileBrowserAction::Activate, "open"),
    (FileBrowserAction::Escape, "back"),
];

/// The Explorer's keys for the shortcuts sheet, one entry per label in table
/// order, with every key that does it.
pub(crate) fn explorer_shortcut_rows() -> Vec<(&'static str, Vec<Vec<&'static str>>)> {
    let mut rows: Vec<(&'static str, Vec<Vec<&'static str>>)> = Vec::new();
    for key in EXPLORER_KEYS {
        match rows.iter_mut().find(|(label, _)| *label == key.label) {
            Some((_, combos)) => combos.push(key.chips()),
            None => rows.push((key.label, vec![key.chips()])),
        }
    }
    rows
}

pub struct FileBrowserView {
    pub cwd: PathBuf,
    /// `raw_entries` filtered and sorted for the preferences: the rows.
    entries: Vec<Entry>,
    /// Every entry of `listed_dir`, as the listing worker read it.
    raw_entries: Vec<Entry>,
    /// The folder `raw_entries` lists. Not `cwd` while its listing loads.
    listed_dir: Option<PathBuf>,
    /// Reads folders off the UI thread (stint 1935); the latest request wins.
    listing_task: BackgroundTask<PathBuf, Listing>,
    /// Where the selection goes when the requested listing lands.
    listing_select: Option<ListingSelect>,
    /// Paste, cut and duplicate, one at a time, off the UI thread.
    operation_task: BackgroundTask<FileJob, JobOutcome>,
    /// The operation running now and its item count, for the status bar.
    running_job: Option<(JobKind, usize)>,
    /// What the last finished operation did, for the status bar.
    operation_note: Option<String>,
    selected: usize,
    multi_selected: BTreeSet<PathBuf>,
    selection_anchor: Option<usize>,
    columns: ColumnModel,
    font_size: f32,
    /// Why `cwd` could not be listed; there is no list to draw.
    listing_error: Option<String>,
    /// Why the last file operation failed; drawn above the list.
    error: Option<String>,
    open_outside_folder: bool,
    // Image preview
    preview_texture: Option<egui::TextureHandle>,
    preview_texture_path: Option<PathBuf>,
    preview_size: Option<[usize; 2]>,
    preview_error: Option<String>,
    image_preview_task: BackgroundTask<PathBuf, egui::ColorImage>,
    image_preview_ctx: Option<egui::Context>,
    // Dir preview
    dir_preview_path: Option<PathBuf>,
    dir_preview_stats: Option<DirStats>,
    dir_preview_task: BackgroundTask<PathBuf, DirStats>,
    // Text preview
    text_preview_path: Option<PathBuf>,
    text_preview: Option<TextPreview>,
    text_preview_error: Option<String>,
    text_preview_task: BackgroundTask<PathBuf, TextPreview>,
    inspector_open: bool,
    inspector_width: f32,
    quick_look_open: bool,
    operation_clipboard: Option<FileOperationClipboard>,
    pending_clipboard_text: Option<String>,
    pending_operation: Option<PendingFileOperation>,
    rename_path: Option<PathBuf>,
    rename_buffer: String,
    /// The rename prompt's open session; see `OpenSession`.
    rename_session: crate::ui::text_field::OpenSession,
    pending_cmds: Vec<ViewCommand>,
    /// When true, the next draw_list pass will scroll the selected row into view.
    pending_scroll: bool,
    /// Where the selected row was last drawn: the actions menu's keyboard
    /// anchor (stint 1940).
    selected_row_rect: Option<egui::Rect>,
    /// Where the toolbar's Actions button was last drawn: the keyboard
    /// anchor with nothing selected (stint 1938).
    actions_button_rect: Option<egui::Rect>,
    /// Remembers which entry was selected when leaving a directory,
    /// so navigating back restores the selection.
    directory_selection_memory: std::collections::HashMap<PathBuf, String>,
    /// The folders visited, for Back and Forward (stint 1939).
    history: history::FolderHistory,
    // Fuzzy + deep search (stint 0814)
    in_search: bool,
    pending_search_open: Option<String>,
    search_query: String,
    search_indices: Vec<usize>, // indices into `entries` that match the query
    search_session: crate::search::SearchSession,
    search_focus_pending: bool,
    /// The search hit the user explicitly chose (keyboard, click) or that a
    /// filesystem refresh must keep. Same-query result updates keep this file
    /// selected wherever it ranks; without it the selection follows the top
    /// result. A query change clears it.
    search_pinned_path: Option<PathBuf>,
    // Slash action palette
    in_palette: bool,
    palette_query: String,
    palette_selected: usize,
    palette_focus_pending: bool,
    palette_cursor_to_end: bool,
    palette_suppress_initial_slash: bool,
    should_close: bool,
    /// Watch on `cwd`, armed lazily from `service_external` and re-armed when
    /// `cwd` moves, so files an agent creates, deletes or renames show up.
    watch: Option<(PathBuf, crate::host::path_watch::PathWatch)>,
    /// In tests: collects paths passed to open_file instead of spawning the system opener.
    #[cfg(test)]
    pub(crate) opened_files: Vec<PathBuf>,
    /// In tests: records the most recent path string copied via `CopyPath`.
    #[cfg(test)]
    pub(crate) last_copied_path: Option<String>,
    /// In tests: captures the last rendered status-bar geometry for alignment assertions.
    #[cfg(test)]
    pub(crate) last_status_bar_layout: Option<StatusBarLayout>,
    /// In tests: the thread that read the last listing applied.
    #[cfg(test)]
    last_listing_thread: Option<std::thread::ThreadId>,
    /// In tests: the thread that ran the last operation applied.
    #[cfg(test)]
    last_operation_thread: Option<std::thread::ThreadId>,
    /// In tests: what the last operation applied returned.
    #[cfg(test)]
    last_operation_result: Option<Result<Vec<PathBuf>, String>>,
    /// In tests: the rename the next operation's cut uses.
    #[cfg(test)]
    rename_for_jobs: fn(&Path, &Path) -> std::io::Result<()>,
    /// In tests: holds the next operation until the test opens it.
    #[cfg(test)]
    job_gate: Option<std::sync::mpsc::Receiver<()>>,
}

/// Where the selection goes when a requested listing lands.
enum ListingSelect {
    /// The entry the user had selected; its row may move.
    Keep(PathBuf),
    /// The entry with this name: the folder the Explorer came up from.
    Name(String),
    /// What an operation created: the first is selected, all if several.
    Created(Vec<PathBuf>),
    /// A restored row.
    Index(usize),
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct StatusBarLayout {
    pub(crate) row_rect: egui::Rect,
    pub(crate) item_count_rect: egui::Rect,
    pub(crate) chip_rects: Vec<egui::Rect>,
    pub(crate) label_rects: Vec<egui::Rect>,
}

/// How many taken names a paste skips before it gives up (stint 1496).
const PASTE_NAME_ATTEMPTS: usize = 100;

/// A copy failure with the I/O kind that caused it.
struct CopyError {
    message: String,
    kind: std::io::ErrorKind,
}

impl CopyError {
    fn new(context: String, err: std::io::Error) -> Self {
        Self {
            message: format!("{context}: {err}"),
            kind: err.kind(),
        }
    }
}

/// Why one paste step stopped.
enum PasteStepError {
    /// Another writer took the chosen name first; nothing was written.
    NameTaken,
    Failed(String),
    /// A cross-volume move copied and verified the item but could not
    /// remove the original (stint 1935).
    CopiedNotRemoved(String),
}

impl PasteStepError {
    fn into_message(self) -> String {
        match self {
            Self::NameTaken => format!(
                "Every free name was taken while pasting ({PASTE_NAME_ATTEMPTS} tried); nothing was overwritten"
            ),
            Self::Failed(message) | Self::CopiedNotRemoved(message) => message,
        }
    }
}

/// Rename `from` to `to` only if nothing is at `to`: fails with
/// `AlreadyExists` instead of replacing a file or an empty folder there, and
/// never follows a symlink at `to` (stint 1496).
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let c_to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both pointers are valid NUL-terminated C strings for the call.
        let status = unsafe { libc::renamex_np(c_from.as_ptr(), c_to.as_ptr(), libc::RENAME_EXCL) };
        if status == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOTSUP) {
            return Err(error);
        }
        // The volume lacks VOL_CAP_INT_RENAME_EXCL (measured: exFAT and FAT32
        // return ENOTSUP for a free name). Fall back to check-then-rename. The
        // race window between the check and the rename returns here, and only
        // on volumes that cannot refuse a replace themselves (stint 1496).
        log_check_then_rename_once(to);
        rename_check_then_rename(from, to)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both pointers are valid NUL-terminated C strings for the call.
        let status = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide = |path: &Path| -> Vec<u16> {
            path.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        };
        let (from, to) = (wide(from), wide(to));
        // SAFETY: both buffers are NUL-terminated UTF-16 paths valid for the
        // call. Without MOVEFILE_REPLACE_EXISTING the move fails if `to` exists.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(from.as_ptr(), to.as_ptr(), 0)
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (from, to);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "a no-replace rename is not available on this platform",
        ))
    }
}

/// Rename only if nothing is at `to` right now: the fallback for volumes
/// without an exclusive rename. Unlike the kernel's exclusive rename, it
/// leaves a window between the check and the rename.
fn rename_check_then_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "a file or folder with that name already exists",
        ));
    }
    fs::rename(from, to)
}

#[cfg(target_os = "macos")]
fn log_check_then_rename_once(to: &Path) {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    LOGGED.call_once(|| {
        log::info!(
            "file_browser: volume of '{}' has no exclusive rename; using check-then-rename",
            to.display()
        )
    });
}

/// Whether `a` and `b` name the same filesystem entry (not following links).
fn same_entry(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(a), Ok(b)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
            return false;
        };
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        // Without inode numbers, only an identical path is the same entry.
        false
    }
}

/// Moves `paths` to the user's real Trash, so Finder's Put Back and Empty
/// Trash see them. `NSFileManager` is chosen over the crate's Finder default
/// because it needs no Automation permission prompt.
fn move_to_system_trash(paths: &[PathBuf]) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let context = {
        let mut context = trash::TrashContext::default();
        trash::macos::TrashContextExtMacos::set_delete_method(
            &mut context,
            trash::macos::DeleteMethod::NsFileManager,
        );
        context
    };
    #[cfg(not(target_os = "macos"))]
    let context = trash::TrashContext::default();
    context
        .delete_all(paths)
        .map_err(|err| format!("Unable to move {} item(s) to the Trash: {err}", paths.len()))
}

impl FileBrowserView {
    /// An Explorer on `cwd` with its first listing applied.
    #[cfg(test)]
    pub fn new(cwd: PathBuf) -> Self {
        let mut app = Self::with_prefs(cwd, &ExplorerPrefs::default());
        app.settle();
        app
    }

    /// An Explorer on `cwd` showing the host's current preferences.
    pub fn with_prefs(cwd: PathBuf, prefs: &ExplorerPrefs) -> Self {
        log::info!("file_browser: opened with middle-elided filenames and tabular counts");
        let mut app = Self {
            cwd,
            entries: Vec::new(),
            raw_entries: Vec::new(),
            listed_dir: None,
            listing_task: BackgroundTask::new("listing", listing::list_dir),
            listing_select: None,
            operation_task: BackgroundTask::new("operation", FileJob::work),
            running_job: None,
            operation_note: None,
            selected: 0,
            multi_selected: BTreeSet::new(),
            selection_anchor: None,
            columns: ColumnModel {
                prefs: prefs.clone(),
                ..ColumnModel::default()
            },
            font_size: FONT_SIZE_DEFAULT,
            listing_error: None,
            error: None,
            open_outside_folder: false,
            preview_texture: None,
            preview_texture_path: None,
            preview_size: None,
            preview_error: None,
            image_preview_task: BackgroundTask::new("preview", preview::read_image),
            image_preview_ctx: None,
            dir_preview_path: None,
            dir_preview_stats: None,
            dir_preview_task: BackgroundTask::new("preview", preview::read_dir),
            text_preview_path: None,
            text_preview: None,
            text_preview_error: None,
            text_preview_task: BackgroundTask::new("preview", preview::read_text),
            inspector_open: false,
            inspector_width: INSPECTOR_DEFAULT_WIDTH,
            quick_look_open: false,
            operation_clipboard: None,
            pending_clipboard_text: None,
            pending_operation: None,
            rename_path: None,
            rename_buffer: String::new(),
            rename_session: crate::ui::text_field::OpenSession::new(),
            pending_cmds: Vec::new(),
            pending_scroll: false,
            selected_row_rect: None,
            actions_button_rect: None,
            directory_selection_memory: std::collections::HashMap::new(),
            history: history::FolderHistory::default(),
            in_search: false,
            pending_search_open: None,
            search_query: String::new(),
            search_indices: Vec::new(),
            search_session: crate::search::SearchSession::new(),
            search_focus_pending: false,
            search_pinned_path: None,
            in_palette: false,
            palette_query: String::new(),
            palette_selected: 0,
            palette_focus_pending: false,
            palette_cursor_to_end: false,
            palette_suppress_initial_slash: false,
            should_close: false,
            watch: None,
            #[cfg(test)]
            opened_files: Vec::new(),
            #[cfg(test)]
            last_copied_path: None,
            #[cfg(test)]
            last_status_bar_layout: None,
            #[cfg(test)]
            last_listing_thread: None,
            #[cfg(test)]
            last_operation_thread: None,
            #[cfg(test)]
            last_operation_result: None,
            #[cfg(test)]
            rename_for_jobs: rename_no_replace,
            #[cfg(test)]
            job_gate: None,
        };
        app.request_listing();
        app
    }

    fn font_scale(&self) -> f32 {
        self.font_size / FONT_SIZE_DEFAULT
    }

    fn row_height(&self) -> f32 {
        (DETAILS_ROW_H * self.font_scale()).round()
    }

    fn header_height(&self) -> f32 {
        (DETAILS_HEADER_H * self.font_scale()).round()
    }

    /// Re-read `cwd` on the listing worker. What is shown stays until the
    /// new listing lands, with the same entry selected.
    fn refresh(&mut self) {
        self.error = None;
        self.request_listing();
    }

    /// `refresh`, then select `paths` (something just created) once listed.
    fn refresh_selecting(&mut self, paths: Vec<PathBuf>) {
        self.refresh();
        if !paths.is_empty() {
            self.listing_select = Some(ListingSelect::Created(paths));
        }
    }

    fn request_listing(&mut self) {
        log::debug!("file_browser: listing requested cwd={}", self.cwd.display());
        self.listing_task.request(self.cwd.clone());
    }

    /// Show `dir` at once, with nothing listed until its listing lands
    /// (the loading state), then place the selection by `select`.
    fn show_folder(&mut self, dir: PathBuf, select: Option<ListingSelect>) {
        log::info!(
            "file_browser: showing '{}'; listing on the worker",
            dir.display()
        );
        self.cwd = dir;
        self.entries.clear();
        self.raw_entries.clear();
        self.listed_dir = None;
        self.listing_error = None;
        self.operation_note = None;
        self.selected = 0;
        self.listing_select = select;
        self.refresh();
    }

    /// What `plexi pane state` shows: the folder, the selection, the mode and
    /// the operation in flight. Read-only; paths are absolute and unfiltered,
    /// as the text editor's `path` is (`socket_policy::VerbPolicy::Operator`).
    fn explorer_state(&self) -> serde_json::Value {
        let mode = if self.pending_operation.is_some() {
            "confirm_trash"
        } else if self.rename_path.is_some() {
            "rename"
        } else if self.in_palette {
            "command_palette"
        } else if self.in_search {
            "searching"
        } else {
            "browsing"
        };
        let pending_trash = self.pending_operation.as_ref().map(|operation| match operation {
            PendingFileOperation::MoveToTrash { paths } => paths,
        });
        let selected = self.selected_paths();
        serde_json::json!({
            "kind": "file_browser",
            "folder": self.cwd,
            "mode": mode,
            "search_query": self.in_search.then_some(&self.search_query),
            "loading": self.is_loading(),
            "entry_count": self.entries.len(),
            "selected_count": selected.len(),
            "selected_paths": selected,
            "pending_trash": pending_trash,
            "operation": {
                "running": self.operation_running().map(JobKind::as_str),
                "items": self.running_job.map(|(_, count)| count),
                "note": self.status_note(),
            },
            "error": self.listing_error.as_ref().or(self.error.as_ref()),
        })
    }

    /// The folder shown is still being read.
    fn is_loading(&self) -> bool {
        self.listing_error.is_none() && self.listed_dir.as_ref() != Some(&self.cwd)
    }

    /// Drain the listing worker. True when a listing was applied.
    fn service_listing(
        &mut self,
        wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
    ) -> bool {
        let Some(answer) = self.listing_task.service(wake) else {
            return false;
        };
        let listing = answer.unwrap_or_else(|error| Listing {
            dir: self.cwd.clone(),
            entries: Err(error),
            #[cfg(test)]
            read_on: std::thread::current().id(),
        });
        self.apply_listing(listing);
        true
    }

    fn apply_listing(&mut self, listing: Listing) {
        if listing.dir != self.cwd {
            log::info!(
                "file_browser: dropped a listing of '{}'; the Explorer shows '{}'",
                listing.dir.display(),
                self.cwd.display()
            );
            return;
        }
        #[cfg(test)]
        {
            self.last_listing_thread = Some(listing.read_on);
        }
        let same_folder = self.listed_dir.as_ref() == Some(&listing.dir);
        let keep = if same_folder {
            self.selected_entry_or_hit().map(|entry| entry.path)
        } else {
            None
        };
        self.listed_dir = Some(listing.dir);
        match listing.entries {
            Ok(entries) => {
                self.listing_error = None;
                self.raw_entries = entries;
            }
            Err(error) => {
                self.listing_error = Some(error);
                self.raw_entries.clear();
            }
        }
        let select = self.listing_select.take().or(keep.map(ListingSelect::Keep));
        self.rebuild_entries(select);
        log::info!(
            "file_browser: listing applied cwd={} entries={}",
            self.cwd.display(),
            self.entries.len()
        );
    }

    /// Filter and sort the listed entries for the preferences, refresh the
    /// filter's results, then place the selection by `select`.
    fn rebuild_entries(&mut self, select: Option<ListingSelect>) {
        let scroll = self.pending_scroll;
        let prefs = &self.columns.prefs;
        let mut entries: Vec<Entry> = self
            .raw_entries
            .iter()
            .filter(|entry| prefs.show_hidden || !entry.name.starts_with('.'))
            .cloned()
            .collect();
        sort_entries(&mut entries, prefs.sort, prefs.folders_first);
        self.entries = entries;
        self.selected = self.selected.min(self.entries.len().saturating_sub(1));
        let live_paths = self
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<BTreeSet<_>>();
        self.multi_selected.retain(|path| live_paths.contains(path));
        if self.in_search {
            // Search rows are ordered hits, not entries: pin the kept file so
            // this rewalk and its background phases keep it selected.
            if let Some(ListingSelect::Keep(path)) = &select {
                self.search_pinned_path = Some(path.clone());
            }
            let shallow = self.shallow_walk_entries();
            let hidden =
                crate::search::HiddenPolicy::from_show_hidden(self.columns.prefs.show_hidden);
            self.search_session
                .update_query(&self.cwd, hidden, &self.search_query, &shallow, true);
            self.apply_search_results_update();
        }
        match select {
            None => {}
            Some(ListingSelect::Keep(path)) => {
                if !self.in_search {
                    self.select_path(&path);
                }
                // Keeping a selection never scrolls: the user may be
                // looking elsewhere.
                self.pending_scroll = scroll;
            }
            Some(ListingSelect::Name(name)) => {
                if let Some(index) = self.entries.iter().position(|e| e.name == name) {
                    self.selected = index;
                }
            }
            Some(ListingSelect::Created(paths)) => {
                if let Some(first) = paths.first() {
                    self.select_path(first);
                }
                if paths.len() > 1 {
                    self.multi_selected = paths.into_iter().collect();
                }
            }
            Some(ListingSelect::Index(index)) => {
                self.selected = index.min(self.entries.len().saturating_sub(1));
            }
        }
    }

    fn shallow_walk_entries(&self) -> Vec<crate::search::WalkEntry> {
        self.entries
            .iter()
            .map(|e| crate::search::WalkEntry {
                path: e.path.clone(),
                rel_path: e.name.clone(),
                file_name: e.name.clone(),
                is_dir: e.is_dir,
                size_bytes: e.size_bytes,
                modified: e.modified,
                depth: 1,
            })
            .collect()
    }

    fn sync_search_indices(&mut self) {
        self.search_indices = self
            .search_session
            .hits()
            .iter()
            .filter_map(|hit| self.entries.iter().position(|e| e.path == hit.path))
            .collect();
    }

    /// Place the selection after the hits for the unchanged query were
    /// replaced (a background phase, a rewalk). A pinned file stays selected
    /// wherever it now ranks; if it left the results, or nothing is pinned,
    /// the selection is the top result. Rows never change identity by index.
    fn apply_search_results_update(&mut self) {
        self.sync_search_indices();
        let Some(pinned) = self.search_pinned_path.clone() else {
            self.selected = 0;
            return;
        };
        match self
            .search_session
            .hits()
            .iter()
            .position(|hit| hit.path == pinned)
        {
            Some(index) => {
                if index != self.selected {
                    log::info!(
                        "file_browser: search results reranked; selection kept on its file (row {} -> {index})",
                        self.selected
                    );
                }
                self.selected = index;
            }
            None => {
                log::info!(
                    "file_browser: selected search result left the results; selecting the top result"
                );
                self.search_pinned_path = None;
                self.selected = 0;
                self.pending_scroll = true;
            }
        }
    }

    /// Select a search hit by row as the user's explicit choice.
    fn pin_search_selection(&mut self, index: usize) {
        if self.selected != index {
            self.open_outside_folder = false;
            self.pending_search_open = None;
        }
        self.selected = index;
        self.search_pinned_path = self
            .search_session
            .hits()
            .get(index)
            .map(|hit| hit.path.clone());
    }

    /// Change the shared preferences: this view shows the result at once and
    /// the host is told, so it can store them and update every other Explorer.
    fn change_prefs(&mut self, change: impl FnOnce(&mut ExplorerPrefs)) {
        let mut prefs = self.columns.prefs.clone();
        change(&mut prefs);
        if self.show_prefs(&prefs) {
            self.pending_cmds.push(ViewCommand::SetExplorerPrefs(prefs));
        }
    }

    /// Show `prefs`; returns whether they differ from what was shown.
    fn show_prefs(&mut self, prefs: &ExplorerPrefs) -> bool {
        if self.columns.prefs == *prefs {
            return false;
        }
        log::info!("file_browser: preferences {:?} -> {prefs:?}", self.columns.prefs);
        let keep = self.selected_entry_or_hit().map(|entry| entry.path);
        self.columns.prefs = prefs.clone();
        // The listing holds hidden entries too: no read is needed.
        self.rebuild_entries(keep.map(ListingSelect::Keep));
        true
    }

    /// Something outside the Explorer changed `cwd`. Unlike `refresh`, an
    /// error on screen stays: it may be what the change was about.
    fn refresh_after_external_change(&mut self) {
        log::info!(
            "file_browser: relisting after external change cwd={}",
            self.cwd.display()
        );
        self.request_listing();
    }

    fn navigate_into(&mut self, path: PathBuf) {
        self.open_outside_folder = false;
        self.pending_search_open = None;
        if let Some(entry) = self.selected_entry() {
            self.directory_selection_memory
                .insert(self.cwd.clone(), entry.name.clone());
        }
        if path != self.cwd {
            self.history.visit(self.cwd.clone());
        }
        self.show_folder(path, None);
        self.pending_scroll = true;
        self.clear_multi_selection();
    }

    pub(crate) fn can_go_back(&self) -> bool {
        self.history.can_back()
    }

    pub(crate) fn can_go_forward(&self) -> bool {
        self.history.can_forward()
    }

    /// Return to the folder visited before this one. False when there is none.
    fn go_back(&mut self) -> bool {
        let Some(target) = self.history.back(self.cwd.clone()) else {
            return false;
        };
        log::info!("file_browser: back to '{}'", target.display());
        self.show_visited_folder(target);
        true
    }

    /// Return to the folder Back left. False when there is none.
    fn go_forward(&mut self) -> bool {
        let Some(target) = self.history.forward(self.cwd.clone()) else {
            return false;
        };
        log::info!("file_browser: forward to '{}'", target.display());
        self.show_visited_folder(target);
        true
    }

    /// Show a folder from the history, with the row that was selected when
    /// the Explorer last left it.
    fn show_visited_folder(&mut self, target: PathBuf) {
        if self.in_search {
            self.exit_search();
        }
        self.open_outside_folder = false;
        self.pending_search_open = None;
        if let Some(entry) = self.selected_entry() {
            self.directory_selection_memory
                .insert(self.cwd.clone(), entry.name.clone());
        }
        let restore_name = self.directory_selection_memory.get(&target).cloned();
        self.show_folder(target, restore_name.map(ListingSelect::Name));
        self.pending_scroll = true;
        self.clear_multi_selection();
    }

    /// Open a file the user activated (Enter, double-click, search-Enter).
    /// Hands the path to the host's single open resolver via `OpenArtifact`
    /// (`OpenInPane`): the host consults `[file_handlers]`, manifest
    /// `file_types`, builtin media players, and finally the OS default opener
    /// (#2283). The File Explorer no longer routes by extension itself — that
    /// logic lives in one place so terminal-driven and Explorer-driven opens
    /// resolve identically.
    fn open_file(&mut self, path: &Path) {
        #[cfg(test)]
        self.opened_files.push(path.to_path_buf());
        if !cfg!(test) {
            log::info!(
                "file_browser: requesting host open-in-pane for '{}'",
                path.display()
            );
        }
        self.pending_cmds.push(ViewCommand::OpenArtifact {
            sender_pane_id: 0, // dispatch.rs stamps the real pane_id
            path: path.to_string_lossy().to_string(),
            mode: ArtifactOpenMode::OpenInPane,
        });
    }

    /// Ask the host to reveal `path` in Finder or open it with its default
    /// app.
    fn open_artifact(&mut self, path: &Path, mode: ArtifactOpenMode) {
        log::info!("file_browser: {mode:?} '{}'", path.display());
        self.pending_cmds.push(ViewCommand::OpenArtifact {
            sender_pane_id: 0, // dispatch.rs stamps the real pane_id
            path: path.to_string_lossy().to_string(),
            mode,
        });
    }

    /// Change the terminal this Explorer opened beside to `folder`: the only
    /// path that writes a `cd` into that terminal (#2145). Browsing must
    /// never inject keystrokes there, where a coding agent may be running.
    fn request_terminal_cd(&mut self, folder: &Path) {
        log::info!(
            "file_browser: explicit cd handoff to linked terminal: '{}'",
            folder.display()
        );
        self.pending_cmds.push(ViewCommand::CdRequest {
            cwd: folder.to_string_lossy().to_string(),
            sender_pane_id: 0,
        });
    }

    fn activate_file(&mut self, path: &Path) {
        if self.in_search {
            self.pin_search_selection(self.selected);
            self.pending_search_open = Some(path.to_string_lossy().into_owned());
        }
        self.open_file(path);
    }

    fn navigate_up(&mut self) {
        if self.in_search {
            self.exit_search();
            return;
        }
        if let Some(parent) = self.cwd.parent().map(|p| p.to_path_buf()) {
            self.open_outside_folder = false;
            let leaving_name = self
                .cwd
                .file_name()
                .map(|n| n.to_string_lossy().to_string());
            self.history.visit(self.cwd.clone());
            let restore_name = self
                .directory_selection_memory
                .remove(&parent)
                .or(leaving_name);
            self.show_folder(parent, restore_name.map(ListingSelect::Name));
            self.pending_scroll = true;
        }
    }

    fn selected_search_hit(&self) -> Option<&crate::search::SearchHit> {
        if self.in_search {
            self.search_session.hits().get(self.selected)
        } else {
            None
        }
    }

    fn entry_from_search_hit(hit: &crate::search::SearchHit) -> Entry {
        let ext = hit
            .path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        let is_image = ext.as_deref().is_some_and(helpers::is_image_extension);
        Entry {
            name: hit.file_name.clone(),
            path: hit.path.clone(),
            is_dir: hit.is_dir,
            is_image,
            size_bytes: hit.size_bytes,
            modified: hit.modified,
            created: None,
            extension: ext,
            permissions: "rw".to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) fn search_result_count(&self) -> usize {
        self.search_session.hits().len()
    }

    #[cfg(test)]
    pub(crate) fn is_in_search(&self) -> bool {
        self.in_search
    }

    fn selected_entry_or_hit(&self) -> Option<Entry> {
        if let Some(entry) = self.selected_entry() {
            return Some(entry.clone());
        }
        self.selected_search_hit().map(Self::entry_from_search_hit)
    }

    fn selected_entry(&self) -> Option<&Entry> {
        if self.in_search {
            let hit = self.search_session.hits().get(self.selected)?;
            self.entries.iter().find(|e| e.path == hit.path)
        } else {
            self.entries.get(self.selected)
        }
    }

    fn selected_visible_entry_indices(&self) -> Vec<usize> {
        let mut indices = self
            .visible_entry_indices()
            .into_iter()
            .filter(|idx| {
                self.entries
                    .get(*idx)
                    .map(|entry| self.multi_selected.contains(&entry.path))
                    .unwrap_or(false)
            })
            .collect::<Vec<_>>();
        if indices.is_empty() {
            if let Some(actual_idx) = self.visible_entry_indices().get(self.selected).copied() {
                indices.push(actual_idx);
            }
        }
        indices
    }

    pub(crate) fn selected_paths(&self) -> Vec<PathBuf> {
        if self.in_search {
            self.selected_search_hit()
                .map(|hit| vec![hit.path.clone()])
                .unwrap_or_default()
        } else {
            self.selected_visible_entry_indices()
                .into_iter()
                .filter_map(|idx| self.entries.get(idx).map(|entry| entry.path.clone()))
                .collect()
        }
    }

    fn selected_count(&self) -> usize {
        if self.in_search {
            usize::from(self.selected_search_hit().is_some())
        } else if self.multi_selected.is_empty() {
            usize::from(self.selected_entry().is_some())
        } else {
            self.multi_selected.len()
        }
    }

    fn is_entry_selected(&self, visible_idx: usize, entry: &Entry) -> bool {
        if self.multi_selected.is_empty() {
            self.selected == visible_idx
        } else {
            self.multi_selected.contains(&entry.path)
        }
    }

    fn clear_multi_selection(&mut self) {
        self.multi_selected.clear();
        self.selection_anchor = None;
    }

    fn set_single_selection(&mut self, visible_idx: usize) {
        if self.in_search {
            self.pin_search_selection(visible_idx);
        } else {
            if self.selected != visible_idx {
                self.open_outside_folder = false;
            }
            self.selected = visible_idx;
        }
        self.clear_multi_selection();
        self.selection_anchor = Some(visible_idx);
    }

    fn toggle_selection(&mut self, visible_idx: usize) {
        let Some(actual_idx) = self.visible_entry_indices().get(visible_idx).copied() else {
            return;
        };
        let Some(path) = self.entries.get(actual_idx).map(|entry| entry.path.clone()) else {
            return;
        };
        if !self.multi_selected.remove(&path) {
            self.multi_selected.insert(path);
        }
        self.selected = visible_idx;
        self.selection_anchor = Some(visible_idx);
        log::info!(
            "file_browser: selection changed count={}",
            self.selected_count()
        );
    }

    fn extend_selection_to(&mut self, visible_idx: usize) {
        if self.selected != visible_idx {
            self.open_outside_folder = false;
        }
        let anchor = self.selection_anchor.unwrap_or(self.selected);
        self.multi_selected.clear();
        let (start, end) = if anchor <= visible_idx {
            (anchor, visible_idx)
        } else {
            (visible_idx, anchor)
        };
        let visible = self.visible_entry_indices();
        for idx in start..=end {
            if let Some(actual_idx) = visible.get(idx).copied() {
                if let Some(entry) = self.entries.get(actual_idx) {
                    self.multi_selected.insert(entry.path.clone());
                }
            }
        }
        self.selected = visible_idx;
        log::info!(
            "file_browser: range selection changed count={}",
            self.selected_count()
        );
    }

    fn select_all_visible(&mut self) {
        self.multi_selected = self
            .visible_entry_indices()
            .into_iter()
            .filter_map(|idx| self.entries.get(idx).map(|entry| entry.path.clone()))
            .collect();
        self.selection_anchor = Some(0);
        log::info!(
            "file_browser: selected all visible entries count={}",
            self.selected_count()
        );
    }

    fn refilter(&mut self) {
        self.open_outside_folder = false;
        self.pending_search_open = None;
        let shallow = self.shallow_walk_entries();
        let hidden = crate::search::HiddenPolicy::from_show_hidden(self.columns.prefs.show_hidden);
        self.search_session
            .update_query(&self.cwd, hidden, &self.search_query, &shallow, false);
        self.sync_search_indices();
        self.search_pinned_path = None;
        self.selected = 0;
        self.pending_scroll = true;
    }

    fn enter_search(&mut self) {
        if !self.in_search {
            self.in_search = true;
            self.search_focus_pending = true;
            log::info!("file_browser: entering search mode");
        }
    }

    fn exit_search(&mut self) {
        if self.in_search {
            self.open_outside_folder = false;
            self.pending_search_open = None;
            self.in_search = false;
            self.search_focus_pending = false;
            self.search_query.clear();
            self.search_indices.clear();
            self.search_session.clear();
            self.search_pinned_path = None;
            self.selected = 0;
            self.pending_scroll = true;
            log::info!("file_browser: exiting search mode");
        }
    }

    pub fn open_palette(&mut self, initial_query: &str) {
        if self.in_search {
            self.exit_search();
        }
        self.in_palette = true;
        self.palette_query = initial_query.to_string();
        self.palette_selected = 0;
        self.palette_focus_pending = true;
        self.palette_cursor_to_end = true;
        self.palette_suppress_initial_slash = initial_query == "/";
        log::info!(
            "file_browser: entering action palette initial_query={:?}",
            initial_query
        );
    }

    pub fn exit_palette(&mut self) {
        self.in_palette = false;
        self.palette_focus_pending = false;
        self.palette_cursor_to_end = false;
        self.palette_suppress_initial_slash = false;
        self.palette_query.clear();
        self.palette_selected = 0;
    }

    pub fn intent_context<'a>(&'a self, selected_paths: &'a [PathBuf]) -> FileExplorerContext<'a> {
        FileExplorerContext::new(
            &self.cwd,
            self.selected_entry(),
            selected_paths,
            &self.entries,
            self.columns.prefs.show_hidden,
            self.columns.prefs.folders_first,
        )
    }

    pub fn parse_intent(&self, input: &str) -> Option<FileExplorerIntent> {
        let selected_paths = self.selected_paths();
        let ctx = self.intent_context(&selected_paths);
        parse_file_explorer_intent(input, &ctx)
    }

    pub fn rank_palette_candidates(&self) -> Vec<PaletteCandidate> {
        let selected_paths = self.selected_paths();
        let ctx = self.intent_context(&selected_paths);
        rank_file_explorer_candidates(&self.palette_query, &ctx)
    }

    fn tab_complete_palette(&mut self) {
        let candidates = self.rank_palette_candidates();
        let Some(chosen) = candidates
            .get(self.palette_selected)
            .or_else(|| candidates.first())
        else {
            return;
        };
        match &chosen.resolution {
            CandidateResolution::NeedsSlot { prompt_prefix, .. } => {
                self.palette_query = (*prompt_prefix).to_string();
                self.palette_selected = 0;
                self.palette_focus_pending = true;
                self.palette_cursor_to_end = true;
            }
            CandidateResolution::Ready(_) => {
                let cmd = chosen
                    .slash_syntax
                    .split_whitespace()
                    .next()
                    .unwrap_or(chosen.slash_syntax);
                self.palette_query = cmd.to_string();
                self.palette_selected = 0;
                self.palette_focus_pending = true;
                self.palette_cursor_to_end = true;
            }
        }
    }

    fn submit_palette(&mut self) {
        let candidates = self.rank_palette_candidates();
        if let Some(chosen) = candidates
            .get(self.palette_selected)
            .or_else(|| candidates.first())
            .cloned()
        {
            match chosen.resolution {
                CandidateResolution::Ready(intent) => {
                    self.exit_palette();
                    if let Err(err) = self.execute_intent(intent) {
                        self.error = Some(err);
                    }
                }
                CandidateResolution::NeedsSlot { prompt_prefix, .. } => {
                    self.palette_query = prompt_prefix.to_string();
                    self.palette_selected = 0;
                    self.palette_focus_pending = true;
                    self.palette_cursor_to_end = true;
                    log::info!(
                        "file_browser: palette prompting for slot prefix={:?}",
                        prompt_prefix
                    );
                }
            }
            return;
        }

        if let Some(intent) = self.parse_intent(&self.palette_query) {
            self.exit_palette();
            if let Err(err) = self.execute_intent(intent) {
                self.error = Some(err);
            }
        }
    }

    pub fn execute_intent(&mut self, intent: FileExplorerIntent) -> Result<(), String> {
        log::info!("file_browser: palette intent={:?}", intent);
        match intent {
            FileExplorerIntent::CreateFile {
                name,
                open_in_editor,
            } => {
                let path = self.cwd.join(&name);
                self.create_entry(&path, false)?;
                if open_in_editor {
                    self.open_file(&path);
                }
                Ok(())
            }
            FileExplorerIntent::CreateFolder { name } => {
                let path = self.cwd.join(&name);
                self.create_entry(&path, true)
            }
            FileExplorerIntent::Rename { target, new_name } => {
                self.rename_path = Some(target);
                let result = self.rename_selected(&new_name);
                self.rename_path = None;
                self.rename_buffer.clear();
                result.map(|_| ())
            }
            FileExplorerIntent::MoveToTrash { targets } => {
                if targets.is_empty() {
                    return Err("No items selected to move to Trash".to_string());
                }
                self.refuse_while_running("Move to Trash")?;
                log::info!(
                    "file_browser: requested move to trash confirmation count={}",
                    targets.len()
                );
                self.pending_operation = Some(PendingFileOperation::MoveToTrash { paths: targets });
                Ok(())
            }
            FileExplorerIntent::OpenInEditor { path } => {
                if path.is_dir() {
                    self.navigate_into(path);
                } else {
                    self.open_file(&path);
                }
                Ok(())
            }
            FileExplorerIntent::OpenWithDefault { path } => {
                log::info!("file_browser: open with default '{}'", path.display());
                self.pending_cmds.push(ViewCommand::OpenArtifact {
                    sender_pane_id: 0,
                    path: path.to_string_lossy().to_string(),
                    mode: plexi_protocol::ArtifactOpenMode::OpenWithDefault,
                });
                Ok(())
            }
            FileExplorerIntent::Reveal { path } => {
                log::info!("file_browser: reveal '{}'", path.display());
                self.pending_cmds.push(ViewCommand::OpenArtifact {
                    sender_pane_id: 0,
                    path: path.to_string_lossy().to_string(),
                    mode: plexi_protocol::ArtifactOpenMode::RevealInFinder,
                });
                Ok(())
            }
            FileExplorerIntent::CdTerminal { path } => {
                let target_dir = if path.is_dir() {
                    path
                } else {
                    path.parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| self.cwd.clone())
                };
                // The only path that writes a `cd` into the linked terminal
                // (#2145): browsing must never inject keystrokes there, where
                // a coding agent may be running.
                log::info!(
                    "file_browser: explicit cd handoff to linked terminal: '{}'",
                    target_dir.display()
                );
                self.pending_cmds.push(ViewCommand::CdRequest {
                    cwd: target_dir.to_string_lossy().to_string(),
                    sender_pane_id: 0,
                });
                self.should_close = true;
                Ok(())
            }
            FileExplorerIntent::SortBy { column, direction } => {
                self.change_prefs(|prefs| {
                    prefs.sort = helpers::SortDescriptor { column, direction };
                });
                Ok(())
            }
            FileExplorerIntent::ToggleHidden { enabled } => {
                self.change_prefs(|prefs| {
                    prefs.show_hidden = enabled.unwrap_or(!prefs.show_hidden);
                });
                Ok(())
            }
            FileExplorerIntent::ToggleFoldersFirst { enabled } => {
                self.change_prefs(|prefs| {
                    prefs.folders_first = enabled.unwrap_or(!prefs.folders_first);
                });
                Ok(())
            }
        }
    }

    /// Called by the host when the linked terminal's CWD changes.
    pub fn sync_cwd(&mut self, new_cwd: PathBuf) {
        if new_cwd == self.cwd {
            return;
        }
        self.open_outside_folder = false;
        self.pending_search_open = None;
        if let Some(entry) = self.selected_entry() {
            self.directory_selection_memory
                .insert(self.cwd.clone(), entry.name.clone());
        }
        let restore_name = self.directory_selection_memory.get(&new_cwd).cloned();
        self.history.visit(self.cwd.clone());
        self.show_folder(new_cwd, restore_name.map(ListingSelect::Name));
        self.pending_scroll = true;
    }

    // ─── Preview ensure methods ──────────────────────────────────────────────

    fn ensure_image_preview(&mut self, ctx: &egui::Context, path: &Path) {
        if self.preview_texture_path.as_deref() == Some(path) {
            return;
        }
        self.preview_texture = None;
        self.preview_texture_path = Some(path.to_path_buf());
        self.preview_size = None;
        self.preview_error = None;

        self.image_preview_ctx = Some(ctx.clone());
        self.image_preview_task.request(path.to_path_buf());
        ctx.request_repaint();
    }

    fn ensure_dir_preview(&mut self, ctx: &egui::Context, path: &Path) {
        if self.dir_preview_path.as_deref() == Some(path) {
            return;
        }
        self.dir_preview_path = Some(path.to_path_buf());
        self.dir_preview_stats = None;
        self.dir_preview_task.request(path.to_path_buf());
        ctx.request_repaint();
    }

    fn ensure_text_preview(&mut self, path: &Path) -> bool {
        if self.text_preview_path.as_deref() == Some(path) {
            return false;
        }
        self.text_preview_path = Some(path.to_path_buf());
        self.text_preview = None;
        self.text_preview_error = None;
        self.text_preview_task.request(path.to_path_buf());
        true
    }

    fn service_previews(
        &mut self,
        wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
    ) -> bool {
        let mut changed = false;
        if let Some(result) = self.image_preview_task.service(wake) {
            let ctx = self.image_preview_ctx.take();
            match result {
                Ok(image) => {
                    if let (Some(ctx), Some(path)) = (ctx, &self.preview_texture_path) {
                        self.preview_size = Some(image.size);
                        self.preview_texture = Some(ctx.load_texture(
                            format!("fb-preview:{}", path.display()),
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
                Err(error) => self.preview_error = Some(error),
            }
            changed = true;
        }
        if let Some(result) = self.dir_preview_task.service(wake) {
            self.dir_preview_stats = result.ok();
            changed = true;
        }
        if let Some(result) = self.text_preview_task.service(wake) {
            match result {
                Ok(preview) => self.text_preview = Some(preview),
                Err(error) => self.text_preview_error = Some(error),
            }
            changed = true;
        }
        changed
    }

    fn toggle_inspector(&mut self) {
        self.inspector_open = !self.inspector_open;
        log::info!(
            "file_browser: inspector {}",
            if self.inspector_open {
                "opened"
            } else {
                "closed"
            }
        );
    }

    fn should_show_inspector(&self, width: f32) -> bool {
        self.inspector_open && width >= INSPECTOR_MIN_WIDTH
    }

    fn toggle_quick_look(&mut self) {
        if self.quick_look_open {
            self.quick_look_open = false;
            log::info!("file_browser: quick look dismissed");
            return;
        }
        if let Some(path) = self.selected_entry().map(|entry| entry.path.clone()) {
            self.quick_look_open = true;
            log::info!("file_browser: quick look opened for '{}'", path.display());
        }
    }

    fn dismiss_quick_look(&mut self) {
        if self.quick_look_open {
            self.quick_look_open = false;
            log::info!("file_browser: quick look dismissed");
        }
    }

    fn unique_child_path(parent: &Path, stem: &str, extension: Option<&str>) -> PathBuf {
        let mut index = 0usize;
        loop {
            let name = if index == 0 {
                match extension {
                    Some(ext) if !ext.is_empty() => format!("{stem}.{ext}"),
                    _ => stem.to_string(),
                }
            } else {
                match extension {
                    Some(ext) if !ext.is_empty() => format!("{stem} {index}.{ext}"),
                    _ => format!("{stem} {index}"),
                }
            };
            let path = parent.join(name);
            // `symlink_metadata`, not `exists`: a dangling symlink still
            // occupies its name, and a paste must never write through it.
            if fs::symlink_metadata(&path).is_err() {
                return path;
            }
            index += 1;
        }
    }

    /// A created dotfile turns hidden files on, so the new entry is listed.
    fn show_hidden_for(&mut self, name: &str) {
        if name.starts_with('.') {
            self.change_prefs(|prefs| prefs.show_hidden = true);
        }
    }

    /// Create the empty file or folder `path`, never replacing what is
    /// there, and select it once the relisting lands.
    fn create_entry(&mut self, path: &Path, folder: bool) -> Result<(), String> {
        let created = if folder {
            fs::create_dir(path)
        } else {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(drop)
        };
        created.map_err(|err| {
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            let msg = if err.kind() == std::io::ErrorKind::AlreadyExists {
                format!("{name} already exists.")
            } else {
                format!("Unable to create '{}': {err}", path.display())
            };
            log::warn!("file_browser: {msg}");
            msg
        })?;
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            self.show_hidden_for(name);
        }
        self.refresh_selecting(vec![path.to_path_buf()]);
        Ok(())
    }

    fn rename_selected(&mut self, new_name: &str) -> Result<PathBuf, String> {
        let Some(source) = self
            .rename_path
            .clone()
            .or_else(|| self.selected_paths().first().cloned())
        else {
            return Err("No selected file to rename".to_string());
        };
        let trimmed = new_name.trim();
        if trimmed.is_empty() || trimmed.contains('/') {
            return Err("Rename requires a non-empty file name".to_string());
        }
        // Rename stays in the source's own directory — `cwd` can differ from
        // the source's parent (search results, host-process cwd) and joining
        // it relocates the file instead of renaming it.
        let target = match source.parent() {
            Some(parent) => parent.join(trimmed),
            None => return Err(format!("'{}' has no parent directory", source.display())),
        };
        // Never replace another entry at the new name, whether it was there
        // already or appeared just now (stint 1496). A name that resolves to
        // the source itself (the same name, or a case-only change on a
        // case-insensitive volume) is not another entry, so it renames as
        // before.
        let result = if same_entry(&source, &target) {
            fs::rename(&source, &target)
        } else {
            rename_no_replace(&source, &target)
        };
        result.map_err(|err| {
            let msg = if err.kind() == std::io::ErrorKind::AlreadyExists {
                format!(
                    "Unable to rename '{}' to '{}': a file or folder with that name already exists",
                    source.display(),
                    target.display()
                )
            } else {
                format!(
                    "Unable to rename '{}' to '{}': {err}",
                    source.display(),
                    target.display()
                )
            };
            log::warn!("file_browser: {msg}");
            msg
        })?;
        log::info!(
            "file_browser: renamed '{}' to '{}'",
            source.display(),
            target.display()
        );
        self.refresh_selecting(vec![target.clone()]);
        Ok(target)
    }

    /// Move to Trash or Rename is open. While one is, the dialog owns the
    /// pane's keys and focus: the search bar and palette register no text
    /// surface, so the focus reconciler cannot hand focus behind the dialog.
    fn dialog_open(&self) -> bool {
        self.pending_operation.is_some() || self.rename_path.is_some()
    }

    fn open_rename_modal(&mut self) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        self.rename_path = Some(entry.path);
        self.rename_buffer = entry.name;
        self.rename_session = crate::ui::text_field::OpenSession::new();
        log::info!("file_browser: rename prompt opened");
    }

    fn confirm_rename_modal(&mut self) {
        let new_name = self.rename_buffer.clone();
        match self.rename_selected(&new_name) {
            Ok(_) => {
                self.rename_path = None;
                self.rename_buffer.clear();
            }
            Err(err) => self.error = Some(err),
        }
    }

    fn cancel_rename_modal(&mut self) {
        if self.rename_path.is_some() {
            log::info!("file_browser: rename prompt cancelled");
        }
        self.rename_path = None;
        self.rename_buffer.clear();
    }

    fn copy_selected(&mut self, operation: FileOperation) {
        let paths = self.selected_paths();
        self.stage_paths(operation, paths);
    }

    fn stage_paths(&mut self, operation: FileOperation, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.operation_clipboard = Some(FileOperationClipboard {
            operation,
            paths: paths.clone(),
        });
        log::info!(
            "file_browser: staged {} path(s) for {:?}",
            paths.len(),
            operation
        );
    }

    /// Copy `source` to `target`. A symlink is copied as a link, never
    /// followed, so a link back to an ancestor cannot make the copy recurse.
    /// Copy `source` to `target`. `created` is set once `target` itself
    /// exists because this call made it, so a failure further down knows
    /// whether there is a partial copy of its own to remove.
    ///
    /// Every create is exclusive (stint 1496): a folder with `create_dir`, a
    /// link with `symlink`, a file with `create_new`. None replaces, truncates
    /// or follows anything already at `target`; a name taken in the meantime
    /// fails with `AlreadyExists`.
    fn copy_path_recursive(
        source: &Path,
        target: &Path,
        created: &mut bool,
    ) -> Result<(), CopyError> {
        let file_type = fs::symlink_metadata(source)
            .map_err(|err| CopyError::new(format!("Unable to read '{}'", source.display()), err))?
            .file_type();
        if file_type.is_symlink() {
            Self::copy_symlink(source, target)?;
            *created = true;
        } else if file_type.is_dir() {
            fs::create_dir(target).map_err(|err| {
                CopyError::new(
                    format!("Unable to create copied folder '{}'", target.display()),
                    err,
                )
            })?;
            *created = true;
            let entries = fs::read_dir(source).map_err(|err| {
                CopyError::new(format!("Unable to read folder '{}'", source.display()), err)
            })?;
            for entry in entries {
                let entry = entry.map_err(|err| {
                    CopyError::new("Unable to read folder entry".to_string(), err)
                })?;
                Self::copy_path_recursive(
                    &entry.path(),
                    &target.join(entry.file_name()),
                    &mut false,
                )?;
            }
        } else {
            Self::copy_file_new(source, target, created)?;
        }
        Ok(())
    }

    /// Copy a file's bytes into a file this call creates with `create_new`,
    /// so nothing already at `target` (a file, or a symlink to one) is ever
    /// opened. `created` is set as soon as `target` exists.
    fn copy_file_new(source: &Path, target: &Path, created: &mut bool) -> Result<(), CopyError> {
        #[cfg(target_os = "macos")]
        match Self::clone_file_new(source, target) {
            Ok(()) => {
                *created = true;
                return Ok(());
            }
            Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => return Err(error),
            // Not clonable here (another volume, not APFS, not a regular
            // file): copy into an exclusively created file instead. Never
            // `fs::copy`, whose fallback opens an existing target and
            // truncates it.
            Err(error) => log::debug!(
                "file_browser: clone unavailable, copying: {}",
                error.message
            ),
        }
        Self::copy_file_new_with(source, target, created, Self::copy_file_contents)
    }

    /// An APFS clone of `source` at `target`, as `fs::copy` makes one. Like
    /// every create here it is exclusive: `fclonefileat` fails with `EEXIST`
    /// when anything (a symlink included) is at `target`.
    #[cfg(target_os = "macos")]
    fn clone_file_new(source: &Path, target: &Path) -> Result<(), CopyError> {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let clone_error = |err| {
            CopyError::new(
                format!(
                    "Unable to clone '{}' to '{}'",
                    source.display(),
                    target.display()
                ),
                err,
            )
        };
        let input = Self::open_regular_file(source).map_err(clone_error)?;
        let to = std::ffi::CString::new(target.as_os_str().as_bytes()).map_err(|err| {
            clone_error(std::io::Error::new(std::io::ErrorKind::InvalidInput, err))
        })?;
        // SAFETY: the descriptor is open for the call and `to` is a valid
        // NUL-terminated path; flags 0 asks for a plain clone.
        let status =
            unsafe { libc::fclonefileat(input.as_raw_fd(), libc::AT_FDCWD, to.as_ptr(), 0) };
        if status == 0 {
            Ok(())
        } else {
            Err(clone_error(std::io::Error::last_os_error()))
        }
    }

    /// Open `source` for reading, refusing anything but a regular file, as
    /// `fs::copy` does.
    fn open_regular_file(source: &Path) -> std::io::Result<fs::File> {
        let input = fs::File::open(source)?;
        if !input.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the source is not a regular file",
            ));
        }
        Ok(input)
    }

    /// `copy_file_new` with the byte copy supplied, so a test can fail it
    /// after `target` exists.
    fn copy_file_new_with(
        source: &Path,
        target: &Path,
        created: &mut bool,
        copy_contents: fn(&mut fs::File, &mut fs::File) -> std::io::Result<()>,
    ) -> Result<(), CopyError> {
        let copy_error = |err| {
            CopyError::new(
                format!(
                    "Unable to copy '{}' to '{}'",
                    source.display(),
                    target.display()
                ),
                err,
            )
        };
        let mut input = Self::open_regular_file(source).map_err(copy_error)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Created with the source's mode from the start, so a private file is
        // never readable by others while it copies (the umask still applies).
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mode = input.metadata().map_err(copy_error)?.permissions().mode();
            options.mode(mode & 0o7777);
        }
        let mut output = options.open(target).map_err(copy_error)?;
        *created = true;
        copy_contents(&mut input, &mut output).map_err(copy_error)
    }

    /// Data and metadata, as `fs::copy` copies them, between open files.
    #[cfg(target_os = "macos")]
    fn copy_file_contents(input: &mut fs::File, output: &mut fs::File) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: both descriptors are open for the duration of the call and
        // owned by `input` and `output`; a null state asks fcopyfile for none.
        let status = unsafe {
            libc::fcopyfile(
                input.as_raw_fd(),
                output.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_DATA | libc::COPYFILE_METADATA,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// Data and permissions, as `fs::copy` copies them, between open files.
    #[cfg(not(target_os = "macos"))]
    fn copy_file_contents(input: &mut fs::File, output: &mut fs::File) -> std::io::Result<()> {
        std::io::copy(input, output)?;
        output.set_permissions(input.metadata()?.permissions())
    }

    /// A single-file paste: `copy_path_recursive`'s file step with
    /// `copy_to_new_path`'s cleanup.
    #[cfg(test)]
    fn copy_file_to_new_path(
        source: &Path,
        target: &Path,
        copy_contents: fn(&mut fs::File, &mut fs::File) -> std::io::Result<()>,
    ) -> Result<(), String> {
        let mut created = false;
        let result = Self::copy_file_new_with(source, target, &mut created, copy_contents);
        Self::finish_copy(target, created, result).map_err(PasteStepError::into_message)
    }

    /// Copy `source` to `target`, a path no entry held when the paste chose
    /// it. If the copy fails after creating `target`, remove that partial
    /// copy (and only it) and say so in the error (stint 1468).
    fn copy_to_new_path(source: &Path, target: &Path) -> Result<(), PasteStepError> {
        let mut created = false;
        let result = Self::copy_path_recursive(source, target, &mut created);
        Self::finish_copy(target, created, result)
    }

    /// Turn a copy's outcome into the paste's: a name another writer took
    /// first is `NameTaken` (nothing was written), and a failure after this
    /// copy created `target` removes that partial copy and says so.
    fn finish_copy(
        target: &Path,
        created: bool,
        result: Result<(), CopyError>,
    ) -> Result<(), PasteStepError> {
        let Err(error) = result else {
            return Ok(());
        };
        if !created {
            if error.kind == std::io::ErrorKind::AlreadyExists {
                return Err(PasteStepError::NameTaken);
            }
            return Err(PasteStepError::Failed(error.message));
        }
        let err = error.message;
        let message = match Self::remove_tree(target) {
            Ok(()) => {
                log::info!(
                    "file_browser: removed partial copy '{}' after a failed paste",
                    target.display()
                );
                format!("{err}. Removed the partial copy '{}'.", target.display())
            }
            Err(remove_err) => {
                log::error!(
                    "file_browser: could not remove partial copy '{}': {remove_err}",
                    target.display()
                );
                format!(
                    "{err}. The partial copy '{}' could not be removed: {remove_err}",
                    target.display()
                )
            }
        };
        Err(PasteStepError::Failed(message))
    }

    /// Remove `target` and everything in it: a partial copy this paste
    /// created, or the original of a verified cross-volume move. Never
    /// follows a symlink: a link is removed as a link, and `remove_dir_all`
    /// does not descend through links inside the folder.
    fn remove_tree(target: &Path) -> Result<(), String> {
        let meta = fs::symlink_metadata(target).map_err(|err| err.to_string())?;
        if meta.file_type().is_dir() {
            fs::remove_dir_all(target)
        } else {
            fs::remove_file(target)
        }
        .map_err(|err| err.to_string())
    }

    /// Recreate the symlink at `source` as `target`, pointing at the same path.
    fn copy_symlink(source: &Path, target: &Path) -> Result<(), CopyError> {
        let link = fs::read_link(source).map_err(|err| {
            CopyError::new(format!("Unable to read link '{}'", source.display()), err)
        })?;
        #[cfg(unix)]
        let result = std::os::unix::fs::symlink(&link, target);
        #[cfg(windows)]
        let result = if source.is_dir() {
            std::os::windows::fs::symlink_dir(&link, target)
        } else {
            std::os::windows::fs::symlink_file(&link, target)
        };
        result.map_err(|err| {
            CopyError::new(
                format!(
                    "Unable to copy link '{}' to '{}'",
                    source.display(),
                    target.display()
                ),
                err,
            )
        })
    }

    /// Refuse to paste a folder into itself or one of its descendants. Copying
    /// would recurse into its own output and moving is impossible.
    fn ensure_not_pasting_into_itself(source: &Path, dest_dir: &Path) -> Result<(), String> {
        let is_real_dir = fs::symlink_metadata(source)
            .map_err(|err| format!("Unable to read '{}': {err}", source.display()))?
            .is_dir();
        if !is_real_dir {
            return Ok(());
        }
        let resolve = |path: &Path| {
            fs::canonicalize(path)
                .map_err(|err| format!("Unable to resolve '{}': {err}", path.display()))
        };
        if resolve(dest_dir)?.starts_with(resolve(source)?) {
            log::info!(
                "file_browser: refused paste of folder '{}' into itself or a subfolder '{}'",
                source.display(),
                dest_dir.display()
            );
            return Err(format!(
                "Cannot paste folder '{}' into itself or one of its subfolders ('{}'). Paste it into a folder outside it.",
                source.display(),
                dest_dir.display()
            ));
        }
        Ok(())
    }

    /// A source's name split for numbering: folders and extensionless files
    /// keep the whole name as the stem.
    fn name_parts<'a>(source: &'a Path, file_name: &'a str) -> (&'a str, Option<&'a str>) {
        if source.is_dir() {
            return (file_name, None);
        }
        match (
            source.file_stem().and_then(|s| s.to_str()),
            source.extension().and_then(|e| e.to_str()),
        ) {
            (Some(s), Some(e)) if !s.is_empty() => (s, Some(e)),
            _ => (file_name, None),
        }
    }

    /// The first free "stem copy.ext", then "stem copy 2.ext", "stem copy 3.ext".
    fn duplicate_child_path(parent: &Path, stem: &str, extension: Option<&str>) -> PathBuf {
        let mut number = 1usize;
        loop {
            let base = if number == 1 {
                format!("{stem} copy")
            } else {
                format!("{stem} copy {number}")
            };
            let name = match extension {
                Some(ext) if !ext.is_empty() => format!("{base}.{ext}"),
                _ => base,
            };
            let path = parent.join(name);
            // `symlink_metadata`, not `exists`: a dangling symlink still
            // occupies its name.
            if fs::symlink_metadata(&path).is_err() {
                return path;
            }
            number += 1;
        }
    }

    /// The operation running now.
    fn operation_running(&self) -> Option<JobKind> {
        self.running_job.map(|(kind, _)| kind)
    }

    /// What the status bar says about operations: the one running, or what
    /// the last one did.
    fn status_note(&self) -> Option<String> {
        match self.running_job {
            Some((kind, count)) => Some(format!(
                "{} {}\u{2026}",
                kind.running(),
                crate::ui::text::format_count_plural(count, "item", "items")
            )),
            None => self.operation_note.clone(),
        }
    }

    /// One file operation runs at a time: `title` waits for it.
    fn refuse_while_running(&self, title: &str) -> Result<(), String> {
        match self.running_job {
            Some((kind, _)) => {
                log::info!("file_browser: {title} refused while {kind:?} runs");
                Err(format!(
                    "{title} is unavailable: {}.",
                    commands::OPERATION_RUNNING
                ))
            }
            None => Ok(()),
        }
    }

    /// Paste what Copy or Cut staged into `cwd`, on the operation worker.
    /// Returns at once; the status bar shows it running until it lands.
    fn start_paste(&mut self) -> Result<(), String> {
        let Some(clipboard) = self.operation_clipboard.clone() else {
            return Ok(());
        };
        self.refuse_while_running("Paste")?;
        let job = FileJob::paste(clipboard.operation, clipboard.paths, self.cwd.clone());
        self.start_job(job);
        Ok(())
    }

    /// Copy each of `paths` beside itself under a free name, on the
    /// operation worker; the copies are selected when it lands.
    fn start_duplicate(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
        if paths.is_empty() {
            return Ok(());
        }
        self.refuse_while_running("Duplicate")?;
        self.start_job(FileJob::duplicate(paths, self.cwd.clone()));
        Ok(())
    }

    fn start_job(&mut self, job: FileJob) {
        let job = self.prepare_job(job);
        log::info!(
            "file_browser: {:?} started items={} folder='{}'",
            job.kind,
            job.sources.len(),
            job.folder.display()
        );
        self.error = None;
        self.operation_note = None;
        self.running_job = Some((job.kind, job.sources.len()));
        self.operation_task.request(job);
    }

    #[cfg(not(test))]
    fn prepare_job(&mut self, job: FileJob) -> FileJob {
        job
    }

    #[cfg(test)]
    fn prepare_job(&mut self, mut job: FileJob) -> FileJob {
        job.rename = self.rename_for_jobs;
        job.gate = self.job_gate.take();
        job
    }

    /// Drain the operation worker. True when an operation finished.
    fn service_operation(
        &mut self,
        wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
    ) -> bool {
        let Some(answer) = self.operation_task.service(wake) else {
            return false;
        };
        let result = match answer {
            Ok(outcome) => self.apply_job_outcome(outcome),
            Err(error) => {
                self.running_job = None;
                Err(format!(
                    "{error}. The operation may have finished in part; check the folder."
                ))
            }
        };
        if let Err(error) = &result {
            self.error = Some(error.clone());
        }
        #[cfg(test)]
        {
            self.last_operation_result = Some(result);
        }
        true
    }

    /// Show what a finished operation did: the clipboard loses what moved,
    /// the folder is relisted with the new items selected, and a failure
    /// names what was already done.
    fn apply_job_outcome(&mut self, outcome: JobOutcome) -> Result<Vec<PathBuf>, String> {
        #[cfg(test)]
        {
            self.last_operation_thread = Some(outcome.ran_on);
        }
        let JobOutcome {
            kind,
            folder,
            sources,
            created,
            done_sources,
            failure,
            ..
        } = outcome;
        self.running_job = None;
        if kind == JobKind::Cut {
            self.trim_clipboard_after_cut(&sources, &done_sources);
        }
        if kind == JobKind::Duplicate {
            for path in &created {
                if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                    self.show_hidden_for(name);
                }
            }
        }
        if folder == self.cwd {
            let select = if kind == JobKind::Duplicate {
                self.clear_multi_selection();
                created.clone()
            } else {
                created.first().cloned().into_iter().collect()
            };
            self.refresh_selecting(select);
        }
        let result = match failure {
            None => Ok(created),
            Some(err) if created.is_empty() => Err(err),
            Some(err) if kind == JobKind::Duplicate => Err(format!(
                "{}. Already duplicated {} of {}.",
                err.trim_end_matches('.'),
                created.len(),
                sources.len()
            )),
            Some(err) => {
                let names: Vec<String> = created
                    .iter()
                    .filter_map(|path| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .collect();
                Err(format!(
                    "{}. Already pasted: {}.",
                    err.trim_end_matches('.'),
                    names.join(", ")
                ))
            }
        };
        self.operation_note = result.as_ref().ok().map(|created| {
            format!(
                "{} {}",
                kind.finished(),
                crate::ui::text::format_count_plural(created.len(), "item", "items")
            )
        });
        result
    }

    /// After a cut, keep only the sources that did not move, so a retry does
    /// not reach for paths that already moved. A Copy or Cut staged while
    /// the cut ran is the user's newer choice and stays as it is.
    fn trim_clipboard_after_cut(&mut self, sources: &[PathBuf], done: &[PathBuf]) {
        let unchanged = self.operation_clipboard.as_ref().is_some_and(|clipboard| {
            clipboard.operation == FileOperation::Cut && clipboard.paths == sources
        });
        if !unchanged {
            log::info!("file_browser: a new Copy or Cut was staged during the move; keeping it");
            return;
        }
        let remaining: Vec<PathBuf> = sources
            .iter()
            .filter(|path| !done.contains(path))
            .cloned()
            .collect();
        self.operation_clipboard = (!remaining.is_empty()).then_some(FileOperationClipboard {
            operation: FileOperation::Cut,
            paths: remaining,
        });
    }

    /// Paste through the production worker and wait for its result.
    #[cfg(test)]
    fn paste_into_current_dir(&mut self) -> Result<Vec<PathBuf>, String> {
        self.last_operation_result = None;
        self.start_paste()?;
        self.settle();
        self.last_operation_result.take().unwrap_or(Ok(Vec::new()))
    }

    /// Duplicate through the production worker and wait for its result.
    #[cfg(test)]
    fn duplicate_paths(&mut self, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, String> {
        self.last_operation_result = None;
        self.start_duplicate(paths)?;
        self.settle();
        self.last_operation_result.take().unwrap_or(Ok(Vec::new()))
    }

    /// `paste_into_current_dir` with the production job run on this thread,
    /// so `target_chosen` can race another writer into each chosen name
    /// before it is written (stint 1496).
    #[cfg(test)]
    fn paste_into_current_dir_with(
        &mut self,
        target_chosen: &mut dyn FnMut(&Path),
    ) -> Result<Vec<PathBuf>, String> {
        let Some(clipboard) = self.operation_clipboard.clone() else {
            return Ok(Vec::new());
        };
        self.refuse_while_running("Paste")?;
        let job = self.prepare_job(FileJob::paste(
            clipboard.operation,
            clipboard.paths,
            self.cwd.clone(),
        ));
        let result = self.apply_job_outcome(job.run(target_chosen));
        self.settle();
        result
    }

    /// `duplicate_paths` with the production job run on this thread; see
    /// `paste_into_current_dir_with`.
    #[cfg(test)]
    fn duplicate_paths_with(
        &mut self,
        paths: Vec<PathBuf>,
        target_chosen: &mut dyn FnMut(&Path),
    ) -> Result<Vec<PathBuf>, String> {
        self.refuse_while_running("Duplicate")?;
        let job = self.prepare_job(FileJob::duplicate(paths, self.cwd.clone()));
        let result = self.apply_job_outcome(job.run(target_chosen));
        self.settle();
        result
    }

    /// Drain the listing and operation workers until neither has work,
    /// blocking on each answer instead of sleeping.
    #[cfg(test)]
    pub(crate) fn settle(&mut self) {
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());
        loop {
            self.service_operation(&wake);
            self.service_listing(&wake);
            let waited_operation = self.operation_task.wait();
            let waited_listing = self.listing_task.wait();
            if !waited_operation && !waited_listing {
                return;
            }
        }
    }

    fn request_move_selected_to_trash(&mut self) {
        let paths = self.selected_paths();
        self.request_move_to_trash(paths);
    }

    /// Open the Move to Trash confirmation for `paths`: the one path for the
    /// key and the registry command.
    fn request_move_to_trash(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if let Err(err) = self.refuse_while_running("Move to Trash") {
            self.error = Some(err);
            return;
        }
        log::info!(
            "file_browser: requested move to trash confirmation count={}",
            paths.len()
        );
        self.pending_operation = Some(PendingFileOperation::MoveToTrash { paths });
    }

    fn confirm_pending_operation(&mut self) -> Result<(), String> {
        let Some(operation) = self.pending_operation.take() else {
            return Ok(());
        };
        self.refuse_while_running("Move to Trash")?;
        match operation {
            PendingFileOperation::MoveToTrash { paths } => {
                move_to_system_trash(&paths)?;
                for source in &paths {
                    log::info!(
                        "file_browser: moved '{}' to the system Trash",
                        source.display()
                    );
                }
            }
        }
        self.refresh();
        self.clear_multi_selection();
        Ok(())
    }

    fn cancel_pending_operation(&mut self) {
        if self.pending_operation.is_some() {
            log::info!("file_browser: cancelled pending file operation");
        }
        self.pending_operation = None;
    }

    fn copy_selected_path(&mut self) {
        let paths = self.selected_paths();
        self.copy_paths(&paths);
    }

    fn copy_paths(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let text = paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        log::info!("file_browser: copied path '{}' to clipboard", text);
        self.pending_clipboard_text = Some(text.clone());
        #[cfg(test)]
        {
            self.last_copied_path = Some(text);
        }
        #[cfg(not(test))]
        if let Ok(mut clipboard) = arboard::Clipboard::new() {
            if let Err(err) = clipboard.set_text(&text) {
                log::warn!("file_browser: clipboard write failed: {err}");
            }
        }
    }

    fn select_path(&mut self, path: &Path) {
        if let Some(idx) = self
            .visible_entry_indices()
            .into_iter()
            .position(|actual_idx| {
                self.entries
                    .get(actual_idx)
                    .map(|entry| entry.path == path)
                    .unwrap_or(false)
            })
        {
            self.selected = idx;
            self.selection_anchor = Some(idx);
            self.pending_scroll = true;
        }
    }

    // ─── Drawing ─────────────────────────────────────────────────────────────

    fn visible_entry_count(&self) -> usize {
        if self.in_search {
            self.search_session.hits().len()
        } else {
            self.entries.len()
        }
    }

    fn visible_entry_indices(&self) -> Vec<usize> {
        if self.in_search {
            self.search_indices.clone()
        } else {
            (0..self.entries.len()).collect()
        }
    }

    fn entry_title(entry: &Entry) -> String {
        if entry.is_dir {
            format!("{}/", entry.name)
        } else {
            entry.name.clone()
        }
    }

    fn entry_kind(entry: &Entry) -> &'static str {
        if entry.is_dir {
            "Folder"
        } else if entry.is_image {
            "Image"
        } else {
            "File"
        }
    }

    fn entry_cell_text(entry: &Entry, column: ColumnId) -> String {
        match column {
            ColumnId::Name => Self::entry_title(entry),
            ColumnId::Kind => Self::entry_kind(entry).to_string(),
            ColumnId::Size => format_size(entry.size_bytes),
            ColumnId::Modified => format_modified(entry.modified),
            ColumnId::Created => format_modified(entry.created),
            ColumnId::Extension => entry
                .extension
                .clone()
                .unwrap_or_else(|| "\u{2014}".to_string()),
            ColumnId::Permissions => entry.permissions.clone(),
        }
    }

    /// Apply one row's click and double-click to the selection. Returns the
    /// navigation target when the row was opened.
    fn apply_row_click(
        &mut self,
        ui: &egui::Ui,
        idx: usize,
        entry: &Entry,
        clicked: bool,
        double_clicked: bool,
    ) -> Option<(PathBuf, bool)> {
        if clicked {
            let modifiers = ui.input(|input| input.modifiers);
            if modifiers.shift {
                self.extend_selection_to(idx);
            } else if modifiers.command {
                self.toggle_selection(idx);
            } else {
                self.set_single_selection(idx);
            }
        }
        if double_clicked {
            self.set_single_selection(idx);
            return Some((entry.path.clone(), entry.is_dir));
        }
        None
    }

    /// Ask the host for the menu of `set` at the right-clicked point.
    fn request_actions_menu(&mut self, response: &egui::Response, set: ViewCommandSet) {
        let at = response
            .interact_pointer_pos()
            .unwrap_or_else(|| response.rect.left_bottom());
        self.pending_cmds.push(ViewCommand::ShowActions {
            pane_id: None,
            at,
            set,
        });
    }

    /// Where the Actions menu opens under the toolbar button: right-aligned
    /// to it, so it stays over this pane.
    fn actions_button_anchor(button: egui::Rect) -> egui::Pos2 {
        egui::pos2(button.right() - style::ACTIONS_MENU_W, button.bottom())
    }

    fn draw_details_table(
        &mut self,
        ui: &mut egui::Ui,
        colors: &Colors,
    ) -> Option<(PathBuf, bool)> {
        let should_scroll = self.pending_scroll;
        self.pending_scroll = false;
        self.selected_row_rect = None;
        self.draw_details_header(ui, colors);

        let row_h = self.row_height();
        let mut navigate_to = None;
        if self.in_search {
            let hits = self.search_session.hits().to_vec();
            if hits.is_empty() {
                let empty_msg = if self.search_session.is_scanning() {
                    "Scanning workspace\u{2026}"
                } else {
                    "No matching files or contents"
                };
                ui.add_space(style::SPACE_SM);
                ui.colored_label(
                    colors.text_dim,
                    egui::RichText::new(empty_msg).size(self.font_size),
                );
                return None;
            }
            for (idx, hit) in hits.iter().enumerate() {
                let entry = Self::entry_from_search_hit(hit);
                let (rect, response) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), row_h),
                    egui::Sense::click(),
                );
                let selected = self.selected == idx;
                if selected {
                    crate::ui::list::scroll_row_into_view(ui, &response, should_scroll);
                    self.selected_row_rect = Some(rect);
                }
                list::paint_table_row_background(ui, rect, selected, response.hovered(), colors);

                self.paint_search_hit_cells(ui, colors, rect, hit, &entry, selected);

                if response.clicked() {
                    self.set_single_selection(idx);
                }
                if response.secondary_clicked() {
                    self.set_single_selection(idx);
                    self.request_actions_menu(&response, ViewCommandSet::Selection);
                }
                if response.double_clicked() {
                    self.set_single_selection(idx);
                    navigate_to = Some((hit.path.clone(), hit.is_dir));
                }
            }
            return navigate_to;
        }
        for (idx, actual_idx) in self.visible_entry_indices().into_iter().enumerate() {
            let entry = self.entries[actual_idx].clone();
            let (rect, response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), row_h),
                egui::Sense::click(),
            );
            let selected = self.is_entry_selected(idx, &entry);
            if self.selected == idx {
                crate::ui::list::scroll_row_into_view(ui, &response, should_scroll);
                self.selected_row_rect = Some(rect);
            }
            list::paint_table_row_background(ui, rect, selected, response.hovered(), colors);

            self.paint_details_cells(ui, colors, rect, &entry, selected);

            if let Some(target) = self.apply_row_click(
                ui,
                idx,
                &entry,
                response.clicked(),
                response.double_clicked(),
            ) {
                navigate_to = Some(target);
            }
            if response.secondary_clicked() {
                // Right-click on a selected row keeps the selection; on
                // another row it targets that row.
                if !selected {
                    self.set_single_selection(idx);
                }
                self.request_actions_menu(&response, ViewCommandSet::Selection);
            }
        }
        // Right-click below the last row opens the Actions menu: nothing
        // there is a selection, and Sort by is one click away.
        let rest = ui.available_height();
        if rest > 0.0 {
            let (_, response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), rest),
                egui::Sense::click(),
            );
            if response.secondary_clicked() {
                self.request_actions_menu(&response, ViewCommandSet::All);
            }
        }
        navigate_to
    }

    fn draw_details_header(&mut self, ui: &mut egui::Ui, colors: &Colors) {
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), self.header_height()),
            egui::Sense::hover(),
        );
        list::paint_table_header_background(ui, rect, colors);
        let header_font = egui::FontId::proportional(self.font_size);
        for (column, cell) in self.details_columns(rect) {
            let handle_rect = egui::Rect::from_min_max(
                egui::pos2(cell.right() - 5.0, cell.top()),
                egui::pos2(cell.right() + 5.0, cell.bottom()),
            );
            let header_response = ui.interact(
                cell,
                ui.id().with(("file-browser-header", column.id.key())),
                egui::Sense::click_and_drag(),
            );
            let resize_response = ui.interact(
                handle_rect,
                ui.id().with(("file-browser-resize", column.id.key())),
                egui::Sense::drag(),
            );
            if header_response.clicked() {
                self.change_prefs(|prefs| prefs.toggle_sort(column.id));
            }
            if header_response.drag_stopped() {
                let delta = header_response.drag_delta().x;
                let offset = if delta < -cell.width() * 0.35 {
                    Some(-1)
                } else if delta > cell.width() * 0.35 {
                    Some(1)
                } else {
                    None
                };
                if let Some(offset) = offset {
                    self.columns.move_column(column.id, offset);
                    log::info!(
                        "file_browser: moved column {} by {}",
                        column.id.key(),
                        offset
                    );
                }
            }
            if resize_response.dragged() {
                let frame_delta = ui.input(|input| input.pointer.delta().x);
                self.columns
                    .resize_column(column.id, column.width + frame_delta);
                log::info!(
                    "file_browser: resized column {} to {:.1}",
                    column.id.key(),
                    self.columns
                        .columns
                        .iter()
                        .find(|candidate| candidate.id == column.id)
                        .map(|candidate| candidate.width)
                        .unwrap_or(column.width)
                );
            }
            let sort = self.columns.prefs.sort;
            let sort_suffix = if sort.column == column.id {
                match sort.direction {
                    SortDirection::Asc => " \u{2191}",
                    SortDirection::Desc => " \u{2193}",
                }
            } else {
                ""
            };
            list::paint_table_header_label(
                ui,
                cell,
                format!("{}{}", column.id.label(), sort_suffix),
                header_font.clone(),
                colors,
            );
            ui.painter().line_segment(
                [
                    egui::pos2(cell.right(), cell.top() + 5.0),
                    egui::pos2(cell.right(), cell.bottom() - 5.0),
                ],
                Stroke::new(1.0_f32, colors.border),
            );
        }
    }

    fn paint_details_cells(
        &self,
        ui: &mut egui::Ui,
        colors: &Colors,
        rect: egui::Rect,
        entry: &Entry,
        selected: bool,
    ) {
        let is_hidden_entry = entry.name.starts_with('.');
        let name_color = if selected || !is_hidden_entry {
            colors.text_primary
        } else {
            colors.text_dim
        };
        let font = egui::FontId::proportional(self.font_size);
        let icon_size = (18.0 * self.font_scale()).round();
        for (column, mut cell) in self.details_columns(rect) {
            if column.id == ColumnId::Name {
                let icon_rect = egui::Rect::from_min_size(
                    egui::pos2(
                        cell.left() + style::SPACE_SM,
                        cell.center().y - icon_size * 0.5,
                    ),
                    egui::vec2(icon_size, icon_size),
                );
                paint_entry_icon(ui.painter(), icon_rect, entry, colors);
                cell.min.x = (icon_rect.right() + 2.0).min(cell.right());
            }
            list::paint_table_cell_text_elided(
                ui,
                cell,
                Self::entry_cell_text(entry, column.id),
                font.clone(),
                if column.id == ColumnId::Name {
                    name_color
                } else {
                    colors.text_dim
                },
                if column.id == ColumnId::Name {
                    crate::ui::text::Side::Middle
                } else {
                    crate::ui::text::Side::Trailing
                },
            );
        }
    }

    fn paint_search_hit_cells(
        &self,
        ui: &mut egui::Ui,
        colors: &Colors,
        rect: egui::Rect,
        hit: &crate::search::SearchHit,
        entry: &Entry,
        selected: bool,
    ) {
        let is_hidden_entry = hit.file_name.starts_with('.');
        let name_color = if selected || !is_hidden_entry {
            colors.text_primary
        } else {
            colors.text_dim
        };
        let font = egui::FontId::proportional(self.font_size);
        let icon_size = (18.0 * self.font_scale()).round();
        for (column, mut cell) in self.details_columns(rect) {
            if column.id == ColumnId::Name {
                let icon_rect = egui::Rect::from_min_size(
                    egui::pos2(
                        cell.left() + style::SPACE_SM,
                        cell.center().y - icon_size * 0.5,
                    ),
                    egui::vec2(icon_size, icon_size),
                );
                paint_entry_icon(ui.painter(), icon_rect, entry, colors);
                cell.min.x = (icon_rect.right() + 2.0).min(cell.right());
                let text_rect = cell.shrink2(egui::vec2(6.0, 0.0));
                if text_rect.width() > 4.0 {
                    let job = crate::ui::search_bar::build_search_hit_job(
                        hit,
                        font.clone(),
                        name_color,
                        colors,
                    );
                    let galley = ui.fonts_mut(|f| f.layout_job(job));
                    let pos = egui::pos2(
                        text_rect.left(),
                        text_rect.center().y - galley.size().y * 0.5,
                    );
                    ui.painter()
                        .with_clip_rect(text_rect)
                        .galley(pos, galley, name_color);
                }
            } else {
                list::paint_table_cell_text(
                    ui,
                    cell,
                    Self::entry_cell_text(entry, column.id),
                    font.clone(),
                    colors.text_dim,
                );
            }
        }
    }

    fn details_columns(&self, rect: egui::Rect) -> Vec<(ColumnConfig, egui::Rect)> {
        let enabled = self.columns.visible_columns().copied().collect::<Vec<_>>();
        let name_min = ColumnId::Name.min_width();
        let mut admitted_secondary = Vec::new();
        let mut used_width = name_min;

        // Progressively admit secondary columns alongside Name in priority order:
        // Modified, then Size, then any extra user-enabled columns.
        let priority_order = [
            ColumnId::Modified,
            ColumnId::Size,
            ColumnId::Kind,
            ColumnId::Created,
            ColumnId::Extension,
            ColumnId::Permissions,
        ];
        for id in priority_order {
            if let Some(col) = enabled.iter().find(|c| c.id == id).copied() {
                let col_w = col.width.max(col.id.min_width());
                if used_width + col_w <= rect.width() {
                    used_width += col_w;
                    admitted_secondary.push(col.id);
                }
            }
        }

        let visible: Vec<ColumnConfig> = enabled
            .into_iter()
            .filter(|c| c.id == ColumnId::Name || admitted_secondary.contains(&c.id))
            .collect();

        let secondary_widths: f32 = visible
            .iter()
            .filter(|c| c.id != ColumnId::Name)
            .map(|c| c.width.max(c.id.min_width()))
            .sum();
        let name_width = (rect.width() - secondary_widths)
            .max(name_min)
            .min(rect.width());

        let mut x = rect.left();
        let mut columns = Vec::with_capacity(visible.len());
        for (idx, column) in visible.iter().enumerate() {
            let col_w = if column.id == ColumnId::Name {
                name_width
            } else {
                column.width.max(column.id.min_width())
            };
            let right = if idx + 1 == visible.len() {
                rect.right()
            } else {
                (x + col_w).min(rect.right())
            };
            columns.push((
                *column,
                egui::Rect::from_min_max(
                    egui::pos2(x, rect.top()),
                    egui::pos2(right, rect.bottom()),
                ),
            ));
            x = right;
        }
        columns
    }

    fn draw_sidebar_preview(&mut self, ui: &mut egui::Ui, colors: &Colors) {
        let entry = match self.selected_entry_or_hit() {
            Some(e) => e,
            None => return,
        };

        if entry.is_image {
            self.draw_image_sidebar(ui, colors, &entry);
        } else if entry.is_dir {
            self.draw_dir_sidebar(ui, colors, &entry);
        } else if is_text_preview_candidate(&entry.path) {
            self.draw_text_sidebar(ui, colors, &entry);
        } else {
            self.draw_generic_sidebar(ui, colors, &entry);
        }
    }

    fn draw_image_sidebar(&mut self, ui: &mut egui::Ui, colors: &Colors, entry: &Entry) {
        let path = entry.path.clone();
        self.ensure_image_preview(ui.ctx(), &path);

        egui::Frame::new()
            .fill(colors.bg_sidebar)
            .stroke(Stroke::new(1.0_f32, colors.border))
            .corner_radius(crate::ui::style::RADIUS_SMALL)
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!("Image \u{00b7} {}", entry.name))
                        .size(style::TEXT_HINT)
                        .color(colors.text_primary)
                        .strong(),
                );
                if let Some([w, h]) = self.preview_size {
                    ui.label(
                        egui::RichText::new(format!("{w}\u{00d7}{h}"))
                            .size(10.0)
                            .color(colors.text_dim),
                    );
                }
                ui.add_space(style::SPACE_SM);
                let preview_max = egui::vec2(ui.available_width(), 220.0);
                let (slot_rect, _) = ui.allocate_exact_size(preview_max, egui::Sense::hover());
                ui.painter().rect_filled(
                    slot_rect,
                    style::RADIUS_MD,
                    colors.bg_darkest.gamma_multiply(0.95),
                );
                ui.painter().rect_stroke(
                    slot_rect,
                    style::RADIUS_MD,
                    Stroke::new(1.0_f32, colors.border),
                    StrokeKind::Inside,
                );
                if let Some(texture) = &self.preview_texture {
                    paint_fitted_texture(ui.painter(), slot_rect, texture);
                } else if let Some(err) = &self.preview_error {
                    ui.painter().text(
                        slot_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        err,
                        egui::FontId::proportional(style::TEXT_META),
                        colors.danger,
                    );
                } else {
                    ui.painter().text(
                        slot_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "Loading\u{2026}",
                        egui::FontId::proportional(style::TEXT_META),
                        colors.text_dim,
                    );
                }
                ui.add_space(6.0);
                if let Some(size) = entry.size_bytes {
                    ui.label(
                        egui::RichText::new(format_size(Some(size)))
                            .size(style::TEXT_META)
                            .color(colors.text_dim),
                    );
                }
            });
    }

    fn draw_dir_sidebar(&mut self, ui: &mut egui::Ui, colors: &Colors, entry: &Entry) {
        let path = entry.path.clone();
        self.ensure_dir_preview(ui.ctx(), &path);
        let stats = self.dir_preview_stats;

        egui::Frame::new()
            .fill(colors.bg_sidebar)
            .stroke(Stroke::new(1.0_f32, colors.border))
            .corner_radius(crate::ui::style::RADIUS_SMALL)
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!("Folder \u{00b7} {}", entry.name))
                        .size(style::TEXT_HINT)
                        .color(colors.text_primary)
                        .strong(),
                );
                ui.separator();
                ui.label(
                    egui::RichText::new(format!("Path: {}", entry.path.display()))
                        .size(style::TEXT_META)
                        .color(colors.text_dim),
                );
                let truncated = stats.map(|s| s.truncated).unwrap_or(false);
                let suffix = if truncated { "+" } else { "" };
                ui.label(
                    egui::RichText::new(format!(
                        "Contains: {}{suffix} folders, {}{suffix} files",
                        stats.map(|s| s.dir_count).unwrap_or(0),
                        stats.map(|s| s.file_count).unwrap_or(0),
                    ))
                    .size(style::TEXT_META)
                    .color(colors.text_primary),
                );
                ui.label(
                    egui::RichText::new(format!(
                        "Immediate file size: {}",
                        format_size(stats.map(|s| s.total_bytes))
                    ))
                    .size(style::TEXT_META)
                    .color(colors.text_primary),
                );
            });
    }

    fn draw_text_sidebar(&mut self, ui: &mut egui::Ui, colors: &Colors, entry: &Entry) {
        let path = entry.path.clone();
        if self.ensure_text_preview(&path) {
            ui.ctx().request_repaint();
        }

        egui::Frame::new()
            .fill(colors.bg_sidebar)
            .stroke(Stroke::new(1.0_f32, colors.border))
            .corner_radius(crate::ui::style::RADIUS_SMALL)
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!("Text \u{00b7} {}", entry.name))
                        .size(style::TEXT_HINT)
                        .color(colors.text_primary)
                        .strong(),
                );
                if let Some(size) = entry.size_bytes {
                    ui.label(
                        egui::RichText::new(format_size(Some(size)))
                            .size(style::TEXT_META)
                            .color(colors.text_dim),
                    );
                }
                ui.separator();
                self.draw_text_preview_body(ui, colors, 150.0, 10);
            });
    }

    fn draw_generic_sidebar(&mut self, ui: &mut egui::Ui, colors: &Colors, entry: &Entry) {
        egui::Frame::new()
            .fill(colors.bg_sidebar)
            .stroke(Stroke::new(1.0_f32, colors.border))
            .corner_radius(crate::ui::style::RADIUS_SMALL)
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(entry.name.clone())
                        .size(style::TEXT_HINT)
                        .color(colors.text_primary)
                        .strong(),
                );
                ui.separator();
                if let Some(size) = entry.size_bytes {
                    ui.label(
                        egui::RichText::new(format_size(Some(size)))
                            .size(style::TEXT_META)
                            .color(colors.text_dim),
                    );
                }
                if let Some(modified) = entry.modified {
                    ui.label(
                        egui::RichText::new(format!(
                            "Modified: {}",
                            format_modified(Some(modified))
                        ))
                        .size(style::TEXT_META)
                        .color(colors.text_dim),
                    );
                }
            });
    }

    fn draw_text_preview_body(
        &self,
        ui: &mut egui::Ui,
        colors: &Colors,
        max_height: f32,
        max_lines: usize,
    ) {
        if let Some(preview) = &self.text_preview {
            let line_count = preview.body.lines().count();
            let mut text = preview
                .body
                .lines()
                .take(max_lines)
                .collect::<Vec<_>>()
                .join("\n");
            if preview.truncated || line_count > max_lines {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push('\u{2026}');
            }
            egui::ScrollArea::vertical()
                .max_height(max_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(text)
                                .monospace()
                                .size(self.font_size)
                                .color(colors.text_primary),
                        )
                        .wrap(),
                    );
                });
        } else if let Some(err) = &self.text_preview_error {
            ui.label(
                egui::RichText::new(err)
                    .size(self.font_size)
                    .color(colors.text_dim),
            );
        } else {
            ui.label(
                egui::RichText::new("Loading\u{2026}")
                    .size(self.font_size)
                    .color(colors.text_dim),
            );
        }
    }

    fn draw_quick_look_modal(&mut self, ctx: &egui::Context, colors: &Colors) {
        if !self.quick_look_open {
            return;
        }
        let entry = match self.selected_entry().cloned() {
            Some(entry) => entry,
            None => {
                self.quick_look_open = false;
                return;
            }
        };
        let title = Self::entry_title(&entry);
        let response = ModalShell::centered("file_browser_quick_look")
            .title(&title)
            .width(style::MODAL_WIDTH_NOTIFY)
            .escape(true)
            .show(ctx, colors, |ui| {
                if entry.is_image {
                    self.draw_quick_look_image(ui, colors, &entry);
                } else if entry.is_dir {
                    self.draw_quick_look_folder(ui, colors, &entry);
                } else if is_text_preview_candidate(&entry.path) {
                    self.draw_quick_look_text(ui, colors, &entry);
                } else {
                    self.draw_quick_look_generic(ui, colors, &entry);
                }
                ui.add_space(style::SPACE_MD);
                let hints = [
                    HintGroup::new(&["Space"], "dismiss"),
                    HintGroup::new(&["Esc"], "dismiss"),
                    HintGroup::new(&["Enter"], "open selected item"),
                ];
                HintBar::new(&hints).show(ui, colors);
            });
        if response.dismissed {
            self.dismiss_quick_look();
        }
    }

    /// Move to Trash on the shared dialog kit: "Cancel Esc" and "Move to Trash
    /// ↵". Trash is destructive, so only a fresh, real Enter runs it: never a
    /// held (repeating) Enter or an injected key or click (stint 1513). Tab
    /// stays inside the dialog and enters at Cancel (stints 1493, 1505).
    fn draw_pending_operation_modal(
        &mut self,
        ctx: &egui::Context,
        colors: &Colors,
        pane_key: u64,
        synthetic_input: bool,
    ) {
        use crate::ui::button::ButtonKind;
        use crate::ui::dialog::{ActionModal, DialogAction, DialogShortcut};
        use egui::{Key, Modifiers};
        let Some(PendingFileOperation::MoveToTrash { paths }) = self.pending_operation.as_ref()
        else {
            return;
        };
        let count = paths.len();
        let actions = [
            DialogAction::new("trash", "Move to Trash", ButtonKind::Danger)
                .destructive()
                .shortcut(DialogShortcut::new(&["Enter"], Modifiers::NONE, Key::Enter)),
            DialogAction::new("cancel", "Cancel", ButtonKind::Secondary)
                .refuses()
                .shortcut(DialogShortcut::new(&["Esc"], Modifiers::NONE, Key::Escape)),
        ];
        let question = format!(
            "Move {count} selected item{} to the Trash?",
            if count == 1 { "" } else { "s" }
        );
        let response = ActionModal::new("file_browser_move_to_trash", "Move to Trash", &actions)
            .focus_surface(crate::ui::focus::SurfaceKey::Pane(pane_key))
            .width(style::MODAL_WIDTH_SM)
            .destructive_input(synthetic_input, paths)
            .show(ctx, colors, |ui| {
                crate::ui::typography::modal_body(ui, &question, colors);
            });
        match response.selected {
            Some("trash") => {
                if let Err(err) = self.confirm_pending_operation() {
                    self.error = Some(err);
                }
            }
            Some("cancel") => self.cancel_pending_operation(),
            _ if response.dismissed => self.cancel_pending_operation(),
            _ => {}
        }
    }

    /// Rename on the shared field dialog (stint 1559): "Cancel Esc" and
    /// "Rename ↵" under the name field, which selects all on open.
    fn draw_rename_modal(&mut self, ctx: &egui::Context, colors: &Colors, pane_key: u64) {
        use crate::ui::button::ButtonKind;
        use crate::ui::dialog::{ActionModal, DialogAction, DialogField, DialogShortcut};
        use egui::{Key, Modifiers};
        if self.rename_path.is_none() {
            return;
        }
        let actions = [
            DialogAction::new("rename", "Rename", ButtonKind::Primary)
                .shortcut(DialogShortcut::new(&["Enter"], Modifiers::NONE, Key::Enter)),
            DialogAction::new("cancel", "Cancel", ButtonKind::Secondary)
                .refuses()
                .shortcut(DialogShortcut::new(&["Esc"], Modifiers::NONE, Key::Escape)),
        ];
        let response = ActionModal::new("file_browser_rename", "Rename", &actions)
            .width(style::MODAL_WIDTH_SM)
            .show_field(
                ctx,
                colors,
                DialogField::singleline(
                    egui::Id::new(("file_browser_rename_input", pane_key)),
                    "",
                    crate::ui::focus::SurfaceKey::Pane(pane_key),
                    self.rename_session,
                    &mut self.rename_buffer,
                ),
            );
        match response.selected {
            Some("rename") => self.confirm_rename_modal(),
            Some("cancel") => self.cancel_rename_modal(),
            _ if response.dismissed => self.cancel_rename_modal(),
            _ => {}
        }
    }

    fn draw_quick_look_image(&mut self, ui: &mut egui::Ui, colors: &Colors, entry: &Entry) {
        self.ensure_image_preview(ui.ctx(), &entry.path);
        if let Some([w, h]) = self.preview_size {
            ui.label(
                egui::RichText::new(format!("Image \u{00b7} {w}\u{00d7}{h}"))
                    .size(style::TEXT_HINT)
                    .color(colors.text_dim),
            );
        }
        ui.add_space(style::SPACE_SM);
        let slot_size = egui::vec2(ui.available_width(), 420.0);
        let (slot_rect, _) = ui.allocate_exact_size(slot_size, egui::Sense::hover());
        ui.painter()
            .rect_filled(slot_rect, style::RADIUS_MD, colors.bg_darkest);
        ui.painter().rect_stroke(
            slot_rect,
            style::RADIUS_MD,
            Stroke::new(1.0_f32, colors.border),
            StrokeKind::Inside,
        );
        if let Some(texture) = &self.preview_texture {
            paint_fitted_texture(ui.painter(), slot_rect, texture);
        } else if let Some(err) = &self.preview_error {
            ui.painter().text(
                slot_rect.center(),
                egui::Align2::CENTER_CENTER,
                err,
                egui::FontId::proportional(style::TEXT_HINT),
                colors.text_dim,
            );
        }
    }

    fn draw_quick_look_folder(&mut self, ui: &mut egui::Ui, colors: &Colors, entry: &Entry) {
        self.ensure_dir_preview(ui.ctx(), &entry.path);
        ui.label(
            egui::RichText::new(entry.path.display().to_string())
                .size(style::TEXT_HINT)
                .monospace()
                .color(colors.text_dim),
        );
        ui.add_space(style::SPACE_SM);
        if let Some(stats) = self.dir_preview_stats {
            let suffix = if stats.truncated { "+" } else { "" };
            ui.label(
                egui::RichText::new(format!(
                    "{}{suffix} folders, {}{suffix} files",
                    stats.dir_count, stats.file_count
                ))
                .size(style::TEXT_BODY)
                .color(colors.text_primary),
            );
            ui.label(
                egui::RichText::new(format!(
                    "Immediate file size: {}",
                    format_size(Some(stats.total_bytes))
                ))
                .size(style::TEXT_HINT)
                .color(colors.text_dim),
            );
        }
    }

    fn draw_quick_look_text(&mut self, ui: &mut egui::Ui, colors: &Colors, entry: &Entry) {
        if self.ensure_text_preview(&entry.path) {
            ui.ctx().request_repaint();
        }
        ui.label(
            egui::RichText::new(entry.path.display().to_string())
                .size(style::TEXT_HINT)
                .monospace()
                .color(colors.text_dim),
        );
        ui.add_space(style::SPACE_SM);
        self.draw_text_preview_body(ui, colors, 420.0, QUICK_LOOK_TEXT_LINES);
    }

    fn draw_quick_look_generic(&mut self, ui: &mut egui::Ui, colors: &Colors, entry: &Entry) {
        ui.label(
            egui::RichText::new(entry.path.display().to_string())
                .size(style::TEXT_HINT)
                .monospace()
                .color(colors.text_dim),
        );
        ui.add_space(style::SPACE_SM);
        if let Some(size) = entry.size_bytes {
            ui.label(
                egui::RichText::new(format!("Size: {}", format_size(Some(size))))
                    .size(style::TEXT_BODY)
                    .color(colors.text_primary),
            );
        }
        ui.label(
            egui::RichText::new(format!("Kind: {}", Self::entry_kind(entry)))
                .size(style::TEXT_BODY)
                .color(colors.text_primary),
        );
        if let Some(modified) = entry.modified {
            ui.label(
                egui::RichText::new(format!("Modified: {}", format_modified(Some(modified))))
                    .size(style::TEXT_HINT)
                    .color(colors.text_dim),
            );
        }
        if MediaKind::for_path(&entry.path)
            .player_plugin_id()
            .is_some()
        {
            ui.add_space(style::SPACE_SM);
            ui.label(
                egui::RichText::new("Press Enter to open with the existing Plexi media player.")
                    .size(style::TEXT_HINT)
                    .color(colors.text_dim),
            );
        }
    }

    fn breadcrumb_segments(path: &Path) -> Vec<(String, PathBuf)> {
        let mut ancestors: Vec<&Path> = path.ancestors().collect();
        ancestors.reverse();
        ancestors
            .into_iter()
            .map(|ancestor| {
                let label = if ancestor.parent().is_none() {
                    ancestor.to_string_lossy().into_owned()
                } else {
                    ancestor
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| ancestor.display().to_string())
                };
                (label, ancestor.to_path_buf())
            })
            .collect()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy controls await kit replacements"
    )]
    fn draw_toolbar(
        &mut self,
        ui: &mut egui::Ui,
        colors: &Colors,
    ) {
        let mut navigate_target: Option<PathBuf> = None;
        let font_size = self.font_size;
        let font_id = egui::FontId::monospace(font_size);

        let toolbar_button = |label| {
            crate::ui::button::KitButton::new(label, colors)
                .kind(crate::ui::button::ButtonKind::Secondary)
                .size(crate::ui::button::ButtonSize::Sm)
        };
        ui.horizontal(|ui| {
            let arrows_reserve = (toolbar_button(BACK_GLYPH).natural_width(ui)
                + toolbar_button(FORWARD_GLYPH).natural_width(ui))
                + style::SPACE_MD;
            let buttons_reserve = toolbar_button(VIEW_LABEL).natural_width(ui)
                + toolbar_button(ACTIONS_LABEL).natural_width(ui)
                + arrows_reserve
                + style::SPACE_MD;
            let max_breadcrumb_w = (ui.available_width() - buttons_reserve).max(48.0);
            let segments = Self::breadcrumb_segments(&self.cwd);

            let measure = |ui: &egui::Ui, s: &str| -> f32 {
                ui.fonts_mut(|f| {
                    f.layout_no_wrap(s.to_owned(), font_id.clone(), egui::Color32::WHITE)
                        .size()
                        .x
                })
            };
            let sep_w = measure(ui, "/") + style::SPACE_XS * 2.0;
            let ellipsis_w = measure(ui, "\u{2026}") + sep_w;

            let mut start = 0usize;
            while start + 1 < segments.len() {
                let prefix_w = if start > 0 { ellipsis_w } else { 0.0 };
                let segs_w: f32 = segments[start..]
                    .iter()
                    .enumerate()
                    .map(|(i, (label, _))| {
                        let w = measure(ui, label) + style::SPACE_XS * 2.0;
                        if i > 0 && segments[start + i - 1].0 != "/" {
                            w + sep_w
                        } else {
                            w
                        }
                    })
                    .sum();
                if prefix_w + segs_w <= max_breadcrumb_w {
                    break;
                }
                start += 1;
            }

            for (glyph, name, id, enabled, keys) in [
                (
                    BACK_GLYPH,
                    "Back",
                    commands::BACK,
                    self.can_go_back(),
                    ["ctrl", "["],
                ),
                (
                    FORWARD_GLYPH,
                    "Forward",
                    commands::FORWARD,
                    self.can_go_forward(),
                    ["ctrl", "]"],
                ),
            ] {
                let hover = format!("{name} ({})", crate::ui::shortcuts::key_text(&keys));
                let clicked = ui
                    .add_enabled_ui(enabled, |ui| {
                        crate::ui::button::toolbar_button(
                            ui,
                            crate::ui::button::KitButton::new(glyph, colors)
                                .text_size(font_size)
                                .text_color(colors.text_primary),
                            &hover,
                        )
                        .clicked()
                    })
                    .inner;
                if clicked {
                    self.run_key_command(id);
                }
            }
            ui.spacing_mut().item_spacing.x = 2.0;
            if start > 0 {
                ui.label(
                    egui::RichText::new("\u{2026}")
                        .size(font_size)
                        .monospace()
                        .color(colors.text_dim),
                );
                ui.label(
                    egui::RichText::new("/")
                        .size(font_size)
                        .monospace()
                        .color(colors.text_dim),
                );
            }

            let visible_slice = &segments[start..];
            for (idx, (label, seg_path)) in visible_slice.iter().enumerate() {
                let is_last = idx + 1 == visible_slice.len();
                if idx > 0 && visible_slice[idx - 1].0 != "/" {
                    ui.label(
                        egui::RichText::new("/")
                            .size(font_size)
                            .monospace()
                            .color(colors.text_dim),
                    );
                }
                let display_label = if visible_slice.len() == 1 {
                    crate::ui::text::elide(
                        ui,
                        label,
                        font_id.clone(),
                        max_breadcrumb_w,
                        crate::ui::text::Side::Leading,
                    )
                } else {
                    label.clone()
                };
                let btn = breadcrumb_segment(ui, &display_label, is_last, font_size, colors);
                if btn.clicked() {
                    navigate_target = Some(seg_path.clone());
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Hand-rolled expansion of `ui.menu_button` (egui's
                // `stationary_menu_impl`): a kit button toggles the popup.
                let bar_id = ui.id().with("view_menu");
                let menu_button = ui.add(toolbar_button(VIEW_LABEL));
                let set_open = menu_button
                    .clicked()
                    .then_some(egui::SetOpenCommand::Toggle);
                egui::Popup::menu(&menu_button)
                    .id(bar_id)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .open_memory(set_open)
                    .show(|ui| {
                        let mut folders_first = self.columns.prefs.folders_first;
                        if ui.checkbox(&mut folders_first, "Folders first").changed() {
                            self.change_prefs(|prefs| prefs.folders_first = folders_first);
                        }
                        let mut show_hidden = self.columns.prefs.show_hidden;
                        if ui.checkbox(&mut show_hidden, "Show hidden files").changed() {
                            self.change_prefs(|prefs| prefs.show_hidden = show_hidden);
                        }
                        let mut inspector = self.inspector_open;
                        if ui.checkbox(&mut inspector, "Inspector").changed() {
                            self.toggle_inspector();
                        }
                        ui.separator();
                        for id in [
                            ColumnId::Kind,
                            ColumnId::Size,
                            ColumnId::Modified,
                            ColumnId::Created,
                            ColumnId::Extension,
                            ColumnId::Permissions,
                        ] {
                            let mut visible = self.columns.prefs.columns.contains(&id);
                            if ui.checkbox(&mut visible, id.label()).changed() {
                                self.change_prefs(|prefs| prefs.set_column_visible(id, visible));
                            }
                        }
                    });
                // Every Explorer command in the host actions menu (stint
                // 1938), there even in an empty folder.
                let actions_button = ui.add(toolbar_button(ACTIONS_LABEL));
                self.actions_button_rect = Some(actions_button.rect);
                if actions_button.clicked() {
                    log::info!("file_browser: Actions button pressed");
                    self.pending_cmds.push(ViewCommand::ShowActions {
                        pane_id: None,
                        at: Self::actions_button_anchor(actions_button.rect),
                        set: ViewCommandSet::All,
                    });
                }
            });
        });

        if let Some(target) = navigate_target {
            if self.in_search {
                self.exit_search();
            }
            self.navigate_into(target);
        }
    }

    fn draw_search_bar(
        &mut self,
        ui: &mut egui::Ui,
        colors: &Colors,
        pane_id: u64,
    ) {
        let claim = std::mem::take(&mut self.search_focus_pending);
        let hit_count = self.search_session.hits().len();
        let scanning = self.search_session.is_scanning();
        let mut bar = crate::ui::search_bar::SearchBar::new(
            ("file_browser_search", pane_id),
            "Search files and contents\u{2026}",
        )
        .claim_focus(claim)
        .font_size(self.font_size)
        .shortcut(if self.in_search {
            None
        } else {
            Some(&["cmd", "F"])
        });
        if self.in_search {
            bar = bar.status(hit_count, scanning);
            if !self.dialog_open() {
                bar = bar.surface(crate::ui::focus::SurfaceKey::Pane(pane_id));
            }
        }
        let out = bar.show(ui, &mut self.search_query, colors);
        if out.changed {
            if !self.in_search {
                self.enter_search();
            }
            self.refilter();
        } else if (out.clicked || out.gained_focus) && !self.in_search {
            self.enter_search();
        }
    }

    fn draw_action_palette(
        &mut self,
        ui: &mut egui::Ui,
        colors: &Colors,
        pane_id: u64,
    ) {
        let claim = std::mem::take(&mut self.palette_focus_pending);
        let cursor_to_end = std::mem::take(&mut self.palette_cursor_to_end);
        let suppress_slash = std::mem::take(&mut self.palette_suppress_initial_slash);
        let input_id = ui.make_persistent_id(("file_browser_palette", pane_id));

        let set_cursor_end = |ctx: &egui::Context, text: &str| {
            let mut state = egui::TextEdit::load_state(ctx, input_id).unwrap_or_default();
            let end = egui::text::CCursor::new(text.chars().count());
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(end)));
            state.store(ctx, input_id);
        };

        let mut clicked_candidate: Option<usize> = None;
        let mut close_clicked = false;
        let mut submitted_from_widget = false;

        ui.add_space(style::SPACE_XS);
        egui::Frame::new()
            .fill(colors.bg_toolbar)
            .stroke(Stroke::new(1.0_f32, colors.accent.gamma_multiply(0.65)))
            .corner_radius(style::RADIUS_MD)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    crate::ui::badge::badge(ui, "ACTION", colors.accent, colors);

                    if !self.dialog_open() {
                        crate::ui::focus::register_default_text_surface(
                            ui.ctx(),
                            crate::ui::focus::SurfaceKey::Pane(pane_id),
                            input_id,
                        );
                        if claim {
                            crate::ui::focus::claim_text_surface(
                                ui.ctx(),
                                crate::ui::focus::SurfaceKey::Pane(pane_id),
                                input_id,
                            );
                        }
                    }
                    if cursor_to_end {
                        set_cursor_end(ui.ctx(), &self.palette_query);
                    }

                    let before = self.palette_query.clone();
                    let clear_reserve = 28.0;
                    let field_w = (ui.available_width() - clear_reserve).max(80.0);
                    let resp = ui
                        .allocate_ui(egui::vec2(field_w, 28.0), |ui| {
                            TextField::singleline(
                                input_id,
                                "Type a /command or intent (e.g. /new file notes.md, /hidden, rename to \u{2026})",
                            )
                            .font_size(self.font_size)
                            .log_name("file_browser_palette")
                            .show(ui, &mut self.palette_query, colors)
                        })
                        .inner;

                    if suppress_slash && self.palette_query.starts_with("//") {
                        self.palette_query =
                            format!("/{}", self.palette_query.trim_start_matches('/'));
                        set_cursor_end(ui.ctx(), &self.palette_query);
                    } else if cursor_to_end {
                        set_cursor_end(ui.ctx(), &self.palette_query);
                    }

                    if self.palette_query != before {
                        self.palette_selected = 0;
                    }

                    let enter_event = ui.input(|i| {
                        i.events.iter().any(|e| {
                            matches!(
                                e,
                                egui::Event::Key {
                                    key: egui::Key::Enter,
                                    pressed: true,
                                    ..
                                }
                            )
                        })
                    });
                    if resp.lost_focus() && enter_event {
                        submitted_from_widget = true;
                    }

                    let close_btn = ui.add(
                        crate::ui::button::KitButton::new("\u{00d7}", colors)
                            .kind(crate::ui::button::ButtonKind::Ghost)
                            .compact()
                            .text_size(self.font_size)
                            .text_color(colors.text_dim),
                    );
                    if close_btn.clicked() {
                        close_clicked = true;
                    }
                });

                let candidates = self.rank_palette_candidates();
                if !candidates.is_empty() {
                    self.palette_selected =
                        self.palette_selected.min(candidates.len().saturating_sub(1));
                }

                // Structured intent preview chip
                ui.add_space(style::SPACE_XS);
                if let Some((badge_label, chip_text, is_ready)) =
                    self.palette_preview_chip(&candidates)
                {
                    let chip_bg = if is_ready {
                        colors.accent.gamma_multiply(0.14)
                    } else {
                        colors.bg_sidebar
                    };
                    let chip_border = if is_ready {
                        colors.accent.gamma_multiply(0.55)
                    } else {
                        colors.border
                    };
                    egui::Frame::new()
                        .fill(chip_bg)
                        .stroke(Stroke::new(1.0_f32, chip_border))
                        .corner_radius(style::RADIUS_SM)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let badge_fill = if is_ready {
                                    colors.accent
                                } else {
                                    colors.bg_hover
                                };
                                crate::ui::badge::badge(ui, badge_label, badge_fill, colors);
                                ui.label(
                                    egui::RichText::new(chip_text)
                                        .size(style::TEXT_META)
                                        .monospace()
                                        .color(colors.text_primary),
                                );
                            });
                        });
                }

                // Ranked candidate list
                ui.add_space(style::SPACE_XS);
                let row_h = (22.0 * self.font_scale()).round().max(20.0);
                // Row text scales with the pane font like the row height does.
                let row_text_size = style::TEXT_META * self.font_scale();
                for (idx, candidate) in candidates
                    .iter()
                    .take(PALETTE_MAX_VISIBLE_CANDIDATES)
                    .enumerate()
                {
                    let (row_rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), row_h),
                        egui::Sense::click(),
                    );
                    let selected = idx == self.palette_selected;
                    list::paint_table_row_background(
                        ui,
                        row_rect,
                        selected,
                        resp.hovered(),
                        colors,
                    );
                    let inner = row_rect.shrink2(egui::vec2(style::SPACE_SM, 0.0));
                    let cmd_font = egui::FontId::monospace(row_text_size);
                    let cmd_color = colors.accent;
                    let cmd_galley = ui.fonts_mut(|f| {
                        f.layout_no_wrap(
                            candidate.slash_syntax.to_string(),
                            cmd_font.clone(),
                            cmd_color,
                        )
                    });
                    let cmd_pos = egui::pos2(
                        inner.left(),
                        inner.center().y - cmd_galley.size().y * 0.5,
                    );
                    let cmd_w = cmd_galley.size().x;
                    ui.painter()
                        .with_clip_rect(inner)
                        .galley(cmd_pos, cmd_galley, cmd_color);

                    let title_left = (inner.left() + cmd_w + style::SPACE_MD).min(inner.right());
                    let title_font = egui::FontId::proportional(row_text_size);
                    let title_color = colors.text_primary;
                    let title_galley = ui.fonts_mut(|f| {
                        f.layout_no_wrap(
                            candidate.title.to_string(),
                            title_font.clone(),
                            title_color,
                        )
                    });
                    let title_pos = egui::pos2(
                        title_left,
                        inner.center().y - title_galley.size().y * 0.5,
                    );
                    let title_w = title_galley.size().x;
                    ui.painter()
                        .with_clip_rect(inner)
                        .galley(title_pos, title_galley, title_color);

                    let subtitle_left = (title_left + title_w).min(inner.right());
                    if subtitle_left < inner.right() {
                        let subtitle_rect = egui::Rect::from_min_max(
                            egui::pos2(subtitle_left, inner.top()),
                            inner.max,
                        );
                        list::paint_table_cell_text(
                            ui,
                            subtitle_rect,
                            format!(" \u{2014} {}", candidate.subtitle),
                            title_font,
                            colors.text_secondary(colors.bg_toolbar),
                        );
                    }

                    if resp.clicked() {
                        clicked_candidate = Some(idx);
                    }
                }
            });

        if close_clicked {
            self.exit_palette();
        } else if let Some(idx) = clicked_candidate {
            self.palette_selected = idx;
            self.submit_palette();
        } else if submitted_from_widget && self.in_palette {
            self.submit_palette();
        }
    }

    pub(crate) fn palette_preview_chip<'a>(
        &self,
        candidates: &'a [PaletteCandidate],
    ) -> Option<(&'static str, &'a str, bool)> {
        if self.palette_query.trim() == "/" && self.palette_selected == 0 {
            return Some((
                "CMD",
                "Type a command or use \u{2191}\u{2193} to choose an action \u{2014} Enter to run",
                false,
            ));
        }
        let active = candidates.get(self.palette_selected)?;
        let is_ready = matches!(active.resolution, CandidateResolution::Ready(_));
        let badge_label = if is_ready { "INTENT" } else { "SLOT" };
        Some((badge_label, active.preview_chip.as_str(), is_ready))
    }

    fn draw_status_bar(&mut self, ui: &mut egui::Ui, colors: &Colors, show_inspector: bool) {
        ui.add_space(style::SPACE_XS);
        ui.separator();
        // Single non-wrapping row. Allocate a fixed STATUS_BAR_ROW_H rect so
        // both the left item-count label and the right-aligned inline hint bar
        // share the exact same vertical center and baseline without nested
        // modal top spacing or horizontal centering.
        let row_rect = egui::Rect::from_min_size(
            ui.cursor().min,
            egui::vec2(ui.available_width(), STATUS_BAR_ROW_H),
        );
        ui.allocate_rect(row_rect, egui::Sense::hover());
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(row_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                let selected_label =
                    crate::ui::text::tabular_count(self.selected_count(), 3, style::TEXT_HINT);
                let mut count_job = egui::text::LayoutJob::default();
                let count_noun = if self.in_search {
                    ("result", "results")
                } else {
                    ("item", "items")
                };
                count_job.append(
                    &format!(
                        "{} · selected: ",
                        crate::ui::text::format_count_plural(
                            self.visible_entry_count(),
                            count_noun.0,
                            count_noun.1,
                        )
                    ),
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::proportional(style::TEXT_HINT),
                        color: colors.text_dim,
                        ..Default::default()
                    },
                );
                count_job.append(
                    selected_label.text(),
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::monospace(style::TEXT_HINT),
                        // Keep the footer's established line box when mixing
                        // the counter font with proportional labels and hints.
                        line_height: Some(ui.fonts_mut(|fonts| {
                            fonts.row_height(&egui::FontId::proportional(style::TEXT_HINT))
                        })),
                        color: colors.text_dim,
                        ..Default::default()
                    },
                );
                let item_count_resp = ui.label(count_job);
                if let Some(note) = self.status_note() {
                    ui.label(
                        egui::RichText::new(format!("\u{00b7} {note}"))
                            .size(style::TEXT_HINT)
                            .color(colors.text_dim),
                    );
                }
                if show_inspector {
                    ui.label(
                        egui::RichText::new("\u{00b7} inspector visible")
                            .size(style::TEXT_HINT)
                            .color(colors.text_dim),
                    );
                }
                // Hints are measured, not breakpointed: drop the least
                // important groups (front of the list) until the rest fit in
                // the width left over after the item-count label.
                let rem = ui.available_width();
                let all_search = [
                    HintGroup::new(&["Esc"], "browse"),
                    HintGroup::new(&["Enter"], "open"),
                    HintGroup::new(&["\u{2191}", "\u{2193}"], "navigate"),
                ];
                let browsing_hints = BROWSING_HINTS
                    .iter()
                    .filter_map(|(action, label)| {
                        let row = EXPLORER_KEYS.iter().find(|row| row.action == *action)?;
                        Some((row.chips(), *label))
                    })
                    .collect::<Vec<_>>();
                let all_normal = browsing_hints
                    .iter()
                    .map(|(chips, label)| HintGroup::new(chips, label))
                    .collect::<Vec<_>>();
                let all: &[HintGroup] = if self.in_search {
                    &all_search
                } else {
                    &all_normal
                };
                let fits = |groups: &[HintGroup]| {
                    let total = groups.iter().map(|g| g.width(ui)).sum::<f32>()
                        + style::SPACE_MD * groups.len().saturating_sub(1) as f32;
                    total + style::SPACE_XL <= rem
                };
                let mut start = 0;
                while start < all.len() - 1 && !fits(&all[start..]) {
                    start += 1;
                }
                let hint_resp = HintBar::new(&all[start..])
                    .inline_status_bar()
                    .show_measured(ui, colors);
                #[cfg(test)]
                {
                    self.last_status_bar_layout = Some(StatusBarLayout {
                        row_rect,
                        item_count_rect: item_count_resp.rect,
                        chip_rects: hint_resp.chip_rects,
                        label_rects: hint_resp.label_rects,
                    });
                }
                #[cfg(not(test))]
                let _ = (item_count_resp, hint_resp);
            },
        );
    }

    /// Read `show_hidden` from outside the module (cross-module host tests
    /// reach `FileBrowserView` through `ViewRuntime::Builtin` + `as_any_mut`,
    /// where the private `columns` field is unreachable).
    #[cfg(test)]
    pub(crate) fn show_hidden(&self) -> bool {
        self.columns.prefs.show_hidden
    }

    /// The paths an open Move to Trash confirmation would trash.
    #[cfg(test)]
    pub(crate) fn pending_trash_paths(&self) -> Option<Vec<PathBuf>> {
        match &self.pending_operation {
            Some(PendingFileOperation::MoveToTrash { paths }) => Some(paths.clone()),
            None => None,
        }
    }

    /// The entry an open Rename dialog renames.
    #[cfg(test)]
    pub(crate) fn rename_target(&self) -> Option<PathBuf> {
        self.rename_path.clone()
    }

    /// The paths a Copy or Cut staged for Paste.
    #[cfg(test)]
    pub(crate) fn staged_paths(&self) -> Option<Vec<PathBuf>> {
        self.operation_clipboard
            .as_ref()
            .map(|clipboard| clipboard.paths.clone())
    }

    /// Queue the same `OpenArtifact` a user activation (Enter / double-click)
    /// queues. The host stamps `sender_pane_id` when it drains the command.
    #[cfg(test)]
    pub(crate) fn request_open_for_test(&mut self, path: &Path) {
        self.open_file(path);
    }

    /// Hold listings unstarted (true) or let them run (false), so a test
    /// can show the loading state.
    #[cfg(test)]
    pub(crate) fn hold_listing_for_test(&mut self, held: bool) {
        self.listing_task.held = held;
    }

    /// Hold the next operation until `gate` opens.
    #[cfg(test)]
    pub(crate) fn gate_next_operation_for_test(&mut self, gate: std::sync::mpsc::Receiver<()>) {
        self.job_gate = Some(gate);
    }

    /// Stage `paths` for Paste, as Copy does.
    #[cfg(test)]
    pub(crate) fn stage_copy_for_test(&mut self, paths: Vec<PathBuf>) {
        self.stage_paths(FileOperation::Copy, paths);
    }

    /// Select the listed entry named `name`; false when none is listed.
    #[cfg(test)]
    pub(crate) fn select_entry_named_for_test(&mut self, name: &str) -> bool {
        match self.entries.iter().position(|e| e.name == name) {
            Some(index) => {
                self.set_single_selection(index);
                true
            }
            None => false,
        }
    }
}

impl FileBrowserView {
    /// Arm the watch on `cwd` (again when `cwd` moved), and relist when it
    /// reports a change.
    fn service_watch(&mut self, wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>) -> bool {
        if self.watch.as_ref().map(|(dir, _)| dir) != Some(&self.cwd) {
            self.watch = None;
            match crate::host::path_watch::PathWatch::new(
                &self.cwd,
                None,
                std::sync::Arc::clone(wake),
                "file_browser",
            ) {
                Ok(watch) => {
                    log::info!("file_browser: watcher armed for cwd={}", self.cwd.display());
                    self.watch = Some((self.cwd.clone(), watch));
                }
                Err(e) => log::warn!("file_browser: cannot watch {}: {e}", self.cwd.display()),
            }
            return false;
        }
        match &self.watch {
            Some((_, watch)) if watch.take_changed() => {
                self.search_session.invalidate_cache();
                self.refresh_after_external_change();
                true
            }
            _ => false,
        }
    }
}

impl View for FileBrowserView {
    fn semantic_state(&self) -> Option<serde_json::Value> {
        Some(self.explorer_state())
    }

    fn service_external(
        &mut self,
        wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
    ) -> bool {
        let mut changed = self.search_session.service_external(wake);
        if changed && self.in_search {
            self.apply_search_results_update();
        }
        changed |= self.service_previews(wake);
        // An operation that lands requests a listing, and so may the
        // watcher: both before the listing drain, so it starts this pass.
        changed |= self.service_operation(wake);
        changed |= self.service_watch(wake);
        changed |= self.service_listing(wake);
        changed
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn type_id(&self) -> &'static str {
        "file_browser"
    }

    fn display_name(&self) -> String {
        self.cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_string())
    }

    #[cfg(test)]
    fn font_size(&self) -> Option<f32> {
        Some(self.font_size)
    }

    fn adjust_font_size(&mut self, delta: f32) {
        self.font_size = (self.font_size + delta).clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
        log::info!("file_browser: font_size -> {}", self.font_size);
    }

    fn reset_font_size(&mut self) {
        self.font_size = FONT_SIZE_DEFAULT;
        log::info!("file_browser: font_size reset -> {}", self.font_size);
    }

    fn ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &ViewRenderContext<'_>,
    ) {
        let colors = ctx.colors;
        if let Some(text) = self.pending_clipboard_text.take() {
            ui.ctx().copy_text(text);
        }
        if self.in_search && self.search_session.poll() {
            self.apply_search_results_update();
        }

        egui::Frame::new()
            .fill(colors.terminal_bg)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                let show_inspector = self.should_show_inspector(ui.available_width());
                self.draw_toolbar(ui, colors);

                if self.in_palette {
                    self.draw_action_palette(ui, colors, ctx.pane_id);
                } else {
                    self.draw_search_bar(ui, colors, ctx.pane_id);
                }

                ui.add_space(style::SPACE_XS);
                let outside_folder = self
                    .open_outside_folder
                    .then_some("The selected file is outside this folder");
                for notice in [outside_folder, self.error.as_deref()].into_iter().flatten() {
                    ui.colored_label(
                        colors.warning,
                        egui::RichText::new(notice).size(self.font_size),
                    );
                }

                let mut navigate_to: Option<(PathBuf, bool)> = None;
                let body_height = (ui.available_height() - STATUS_BAR_H).max(0.0);

                let notice = match &self.listing_error {
                    Some(err) => Some(err.as_str()),
                    None if self.entries.is_empty() && !self.in_search => {
                        Some(if self.is_loading() {
                            "Loading\u{2026}"
                        } else {
                            "Empty directory"
                        })
                    }
                    None => None,
                };
                if let Some(notice) = notice {
                    let notice = egui::RichText::new(notice).size(self.font_size);
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), body_height),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            // Fill the body, so the status bar stays where the
                            // rows end and nothing moves when they arrive.
                            ui.set_min_size(ui.available_size());
                            ui.colored_label(colors.text_dim, notice);
                        },
                    );
                } else if show_inspector {
                    let total_width = ui.available_width();
                    let max_inspector_width =
                        (total_width - DETAILS_TABLE_MIN_WIDTH - INSPECTOR_SPLITTER_W)
                            .min(total_width * 0.45)
                            .max(INSPECTOR_MIN_PANEL_WIDTH);
                    self.inspector_width = self
                        .inspector_width
                        .clamp(INSPECTOR_MIN_PANEL_WIDTH, max_inspector_width);
                    let list_width = total_width - self.inspector_width - INSPECTOR_SPLITTER_W;

                    ui.horizontal(|ui| {
                        ui.set_height(body_height);
                        ui.allocate_ui_with_layout(
                            egui::vec2(list_width, body_height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                egui::ScrollArea::vertical()
                                    // animated(false): required by scroll_row_into_view —
                                    // see src/ui/list.rs.
                                    .animated(false)
                                    .id_salt("fb_list")
                                    .auto_shrink([false, false])
                                    .max_height(body_height)
                                    .show(ui, |ui| {
                                        navigate_to = self.draw_details_table(ui, colors);
                                    });
                            },
                        );
                        let (splitter_rect, splitter_response) = ui.allocate_exact_size(
                            egui::vec2(INSPECTOR_SPLITTER_W, body_height),
                            egui::Sense::drag(),
                        );
                        if splitter_response.dragged() {
                            let delta = ui.input(|input| input.pointer.delta().x);
                            self.inspector_width = (self.inspector_width - delta)
                                .clamp(INSPECTOR_MIN_PANEL_WIDTH, max_inspector_width);
                        }
                        if splitter_response.drag_stopped() {
                            log::info!(
                                "file_browser: inspector resized to {:.1}",
                                self.inspector_width
                            );
                        }
                        ui.painter().line_segment(
                            [
                                egui::pos2(splitter_rect.center().x, splitter_rect.top()),
                                egui::pos2(splitter_rect.center().x, splitter_rect.bottom()),
                            ],
                            Stroke::new(1.0_f32, colors.border),
                        );
                        ui.allocate_ui_with_layout(
                            egui::vec2(self.inspector_width, body_height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                self.draw_sidebar_preview(ui, colors);
                            },
                        );
                    });
                } else {
                    egui::ScrollArea::vertical()
                        // animated(false): required by scroll_row_into_view —
                        // see src/ui/list.rs.
                        .animated(false)
                        .id_salt("fb_list")
                        .auto_shrink([false, false])
                        .max_height(body_height)
                        .show(ui, |ui| {
                            navigate_to = self.draw_details_table(ui, colors);
                        });
                }

                self.draw_status_bar(ui, colors, show_inspector);

                if let Some((path, is_dir)) = navigate_to {
                    if is_dir {
                        self.exit_search();
                        self.navigate_into(path);
                    } else {
                        self.activate_file(&path);
                    }
                }
            });

        self.draw_quick_look_modal(ui.ctx(), colors);
        self.draw_pending_operation_modal(ui.ctx(), colors, ctx.pane_id, ctx.synthetic_input);
        self.draw_rename_modal(ui.ctx(), colors, ctx.pane_id);
    }

    fn handle_key(
        &mut self,
        input: &crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        use crate::app::view_trait::KeyDisposition;
        let mode = if self.in_palette {
            Mode::Palette
        } else if self.in_search {
            Mode::Search
        } else {
            Mode::Normal
        };
        let action = classify_key(input, self.in_search || self.in_palette);
        log::debug!("file_browser: handle_key mode={mode:?} action={action:?}");

        // An open Move to Trash or Rename dialog is an `ActionModal`: it owns
        // Enter and Tab when it draws, behind its destructive-input guard, so
        // those keys stay in the buffer for it. Escape is the one exception:
        // egui drops the field's focus on Escape before the dialog draws, and
        // the host then hands that Escape here and consumes it, so this is
        // where the dialog's Cancel runs from the keyboard.
        if self.dialog_open() {
            if action == Some(FileBrowserAction::Escape) {
                self.cancel_pending_operation();
                self.cancel_rename_modal();
                return KeyDisposition::Consumed;
            }
            return KeyDisposition::Passthrough;
        }

        // Esc steps back one layer per press. A held Esc's repeats do
        // nothing, and are claimed so they never reach the host's close-view
        // fallback: the Explorer split closes only through close-pane.
        if action.is_none()
            && input.events().iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: egui::Key::Escape,
                        pressed: true,
                        repeat: true,
                        ..
                    }
                )
            })
        {
            return KeyDisposition::Consumed;
        }

        if self.quick_look_open {
            match action {
                Some(FileBrowserAction::Escape) | Some(FileBrowserAction::ToggleQuickLook) => {
                    self.dismiss_quick_look();
                    return KeyDisposition::Consumed;
                }
                Some(FileBrowserAction::Activate) => {
                    if let Some(entry) = self.selected_entry_or_hit() {
                        self.dismiss_quick_look();
                        if entry.is_dir {
                            self.navigate_into(entry.path);
                        } else {
                            self.open_file(&entry.path);
                        }
                    }
                    return KeyDisposition::Consumed;
                }
                _ => return KeyDisposition::Consumed,
            }
        }

        match (mode, action) {
            // Palette mode actions
            (Mode::Palette, Some(FileBrowserAction::Escape)) => {
                self.exit_palette();
                KeyDisposition::Consumed
            }
            (Mode::Palette, Some(FileBrowserAction::Activate)) => {
                for event in input.events() {
                    match event {
                        egui::Event::Text(t) => self.palette_query.push_str(t),
                        egui::Event::Paste(p) => self.palette_query.push_str(p),
                        _ => {}
                    }
                }
                self.submit_palette();
                KeyDisposition::Consumed
            }
            (Mode::Palette, Some(FileBrowserAction::TabComplete)) => {
                self.tab_complete_palette();
                KeyDisposition::Consumed
            }
            (Mode::Palette, Some(FileBrowserAction::SelectNext)) => {
                let count = self
                    .rank_palette_candidates()
                    .len()
                    .min(PALETTE_MAX_VISIBLE_CANDIDATES);
                if count > 0 {
                    self.palette_selected = (self.palette_selected + 1).min(count - 1);
                }
                KeyDisposition::Consumed
            }
            (Mode::Palette, Some(FileBrowserAction::SelectPrev)) => {
                self.palette_selected = self.palette_selected.saturating_sub(1);
                KeyDisposition::Consumed
            }
            (Mode::Palette, Some(FileBrowserAction::Backspace)) => {
                self.palette_query.pop();
                self.palette_selected = 0;
                KeyDisposition::Consumed
            }
            (Mode::Palette, Some(FileBrowserAction::AppendText(text))) => {
                if std::mem::take(&mut self.palette_suppress_initial_slash) && text == "/" {
                    return KeyDisposition::Consumed;
                }
                self.palette_query.push_str(&text);
                if self.palette_query.starts_with("//") {
                    self.palette_query = format!("/{}", self.palette_query.trim_start_matches('/'));
                }
                self.palette_selected = 0;
                KeyDisposition::Consumed
            }
            (Mode::Palette, Some(FileBrowserAction::EnterSearch)) => {
                self.exit_palette();
                self.in_search = true;
                self.search_focus_pending = true;
                self.search_query.clear();
                self.refilter();
                log::info!("file_browser: entering search mode");
                KeyDisposition::Consumed
            }
            (Mode::Palette, _) => KeyDisposition::Consumed,
            // Escape steps back one layer per press: dialogs, Quick Look and
            // the slash bar are handled above; then the filter, then a
            // multi-selection, then up one folder. It never closes the pane.
            (Mode::Search, Some(FileBrowserAction::Escape)) => {
                self.exit_search();
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::Escape)) => {
                if self.multi_selected.is_empty() {
                    self.navigate_up();
                } else {
                    self.clear_multi_selection();
                    log::info!("file_browser: Esc cleared the multi-selection");
                }
                KeyDisposition::Consumed
            }
            (Mode::Normal | Mode::Search, Some(FileBrowserAction::ToggleHidden)) => {
                self.change_prefs(|prefs| prefs.show_hidden = !prefs.show_hidden);
                KeyDisposition::Consumed
            }
            // NavigateUp (←): global — no modal conflict
            (Mode::Normal, Some(FileBrowserAction::NavigateUp)) => {
                self.navigate_up();
                KeyDisposition::Consumed
            }
            (Mode::Search, Some(FileBrowserAction::Backspace)) => {
                self.search_query.pop();
                self.refilter();
                KeyDisposition::Consumed
            }
            // Search mode actions
            (Mode::Search, Some(FileBrowserAction::Activate)) => {
                if let Some(hit) = self.search_session.hits().get(self.selected).cloned() {
                    if hit.is_dir {
                        self.exit_search();
                        self.navigate_into(hit.path);
                    } else {
                        self.activate_file(&hit.path);
                    }
                }
                KeyDisposition::Consumed
            }
            (Mode::Search, Some(FileBrowserAction::SelectNext)) => {
                let last = self.search_session.hits().len().saturating_sub(1);
                self.pin_search_selection((self.selected + 1).min(last));
                self.pending_scroll = true;
                KeyDisposition::Consumed
            }
            (Mode::Search, Some(FileBrowserAction::SelectPrev)) => {
                self.pin_search_selection(self.selected.saturating_sub(1));
                self.pending_scroll = true;
                KeyDisposition::Consumed
            }
            (Mode::Search, Some(FileBrowserAction::AppendText(text))) => {
                self.search_query.push_str(&text);
                self.refilter();
                KeyDisposition::Consumed
            }
            (Mode::Search, Some(FileBrowserAction::EnterSearch)) => {
                self.search_focus_pending = true;
                KeyDisposition::Consumed
            }
            // Search mode consumes all unhandled input
            (Mode::Search, _) => KeyDisposition::Consumed,
            // Normal mode actions
            (Mode::Normal, Some(FileBrowserAction::EnterSearch)) => {
                self.enter_search();
                self.search_query.clear();
                self.refilter();
                KeyDisposition::Consumed
            }
            // `/` cannot begin a file name, so it starts no filter; once the
            // filter has text it types like any other character.
            (Mode::Normal, Some(FileBrowserAction::AppendText(text)))
                if text.trim_start_matches('/').is_empty() =>
            {
                log::debug!("file_browser: '/' starts no filter");
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::AppendText(text))) => {
                let text = text.trim_start_matches('/').to_owned();
                self.enter_search();
                self.search_query.push_str(&text);
                self.refilter();
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::EnterPaletteSlash)) => {
                self.open_palette("/");
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::SelectNext)) if !self.entries.is_empty() => {
                let last = self.entries.len().saturating_sub(1);
                let next = (self.selected + 1).min(last);
                if input.modifiers().shift {
                    self.extend_selection_to(next);
                } else {
                    self.set_single_selection(next);
                }
                self.pending_scroll = true;
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::SelectPrev)) if !self.entries.is_empty() => {
                let prev = self.selected.saturating_sub(1);
                if input.modifiers().shift {
                    self.extend_selection_to(prev);
                } else {
                    self.set_single_selection(prev);
                }
                self.pending_scroll = true;
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::SelectFirst)) if !self.entries.is_empty() => {
                self.set_single_selection(0);
                self.pending_scroll = true;
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::SelectLast)) if !self.entries.is_empty() => {
                self.set_single_selection(self.entries.len().saturating_sub(1));
                self.pending_scroll = true;
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::PageDown)) if !self.entries.is_empty() => {
                let last = self.entries.len().saturating_sub(1);
                self.set_single_selection((self.selected + 10).min(last));
                self.pending_scroll = true;
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::PageUp)) if !self.entries.is_empty() => {
                self.set_single_selection(self.selected.saturating_sub(10));
                self.pending_scroll = true;
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::Activate)) if !self.entries.is_empty() => {
                if let Some(entry) = self.selected_entry().cloned() {
                    if entry.is_dir {
                        self.navigate_into(entry.path);
                    } else {
                        self.open_file(&entry.path);
                    }
                }
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::ToggleQuickLook))
                if !self.entries.is_empty() =>
            {
                self.toggle_quick_look();
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::SelectAll)) if !self.entries.is_empty() => {
                self.select_all_visible();
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::Rename)) if !self.entries.is_empty() => {
                self.open_rename_modal();
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::Copy)) if !self.entries.is_empty() => {
                self.copy_selected(FileOperation::Copy);
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::Cut)) if !self.entries.is_empty() => {
                self.copy_selected(FileOperation::Cut);
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::Paste)) => {
                if let Err(err) = self.start_paste() {
                    self.error = Some(err);
                }
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::MoveToTrash)) if !self.entries.is_empty() => {
                self.request_move_selected_to_trash();
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::CopyPath)) => {
                self.copy_selected_path();
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::Duplicate)) => {
                self.run_key_command(commands::DUPLICATE);
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::Back)) => {
                self.run_key_command(commands::BACK);
                KeyDisposition::Consumed
            }
            (Mode::Normal, Some(FileBrowserAction::Forward)) => {
                self.run_key_command(commands::FORWARD);
                KeyDisposition::Consumed
            }
            _ => KeyDisposition::Passthrough,
        }
    }

    fn take_pending_commands(&mut self) -> Vec<ViewCommand> {
        std::mem::take(&mut self.pending_cmds)
    }

    fn commands(&self) -> Option<crate::host::keys::ViewCommands> {
        Some(self.explorer_commands())
    }

    fn keyboard_actions_menu(&self) -> Option<(egui::Pos2, ViewCommandSet)> {
        match self.selected_row_rect {
            Some(rect) => Some((
                egui::pos2(rect.left() + style::SPACE_XL, rect.bottom()),
                ViewCommandSet::Selection,
            )),
            None => self
                .actions_button_rect
                .map(|button| (Self::actions_button_anchor(button), ViewCommandSet::All)),
        }
    }

    fn run_command(
        &mut self,
        id: &str,
        scope: &crate::host::keys::ViewCommandScope,
        args: &[String],
    ) -> Result<(), String> {
        self.run_explorer_command(id, scope, args)
    }

    fn check_command(
        &self,
        id: &str,
        scope: &crate::host::keys::ViewCommandScope,
        args: &[String],
    ) -> Result<(), String> {
        self.check_explorer_command(id, scope, args)
    }

    fn complete_command_field(
        &self,
        id: &str,
        scope: &crate::host::keys::ViewCommandScope,
        field: usize,
        values: &[String],
    ) -> Option<String> {
        self.complete_explorer_field(id, scope, field, values)
    }

    fn apply_explorer_prefs(&mut self, prefs: &ExplorerPrefs) {
        self.show_prefs(prefs);
    }

    fn artifact_guard_finished(&mut self, path: &str, mode: ArtifactOpenMode, allowed: bool) {
        self.open_outside_folder = !allowed;
        if mode == ArtifactOpenMode::OpenInPane && self.pending_search_open.as_deref() == Some(path) {
            self.pending_search_open = None;
            if allowed {
                self.exit_search();
            }
        }
    }

    fn keyboard_capture(&self) -> bool {
        self.quick_look_open || self.dialog_open()
    }

    fn runs_chord_while_typing(&self, chord: &crate::app::input_router::PlexiInput) -> bool {
        self.in_search
            && !self.dialog_open()
            && classify_key(chord, true) == Some(FileBrowserAction::ToggleHidden)
    }

    fn submit_on_focused_text_input_enter(&self) -> bool {
        (self.in_search || self.in_palette) && !self.dialog_open()
    }

    fn wants_close(&self) -> bool {
        self.should_close
    }

    fn sync_cwd(&mut self, new_cwd: &std::path::Path) {
        self.sync_cwd(new_cwd.to_path_buf());
    }

    fn serialize_state(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "cwd": self.cwd.display().to_string(),
            "selected": self.selected,
            "columns": self.columns.layout_json(),
            "font_size": self.font_size,
        }))
    }

    fn restore_state(&mut self, state: &serde_json::Value) {
        let select = state["selected"]
            .as_u64()
            .map(|sel| ListingSelect::Index(sel as usize));
        match state["cwd"].as_str().map(PathBuf::from) {
            Some(path) if path.is_dir() => self.show_folder(path, select),
            _ if self.is_loading() => self.listing_select = select.or(self.listing_select.take()),
            _ => {
                if let Some(ListingSelect::Index(sel)) = select {
                    self.selected = sel.min(self.entries.len().saturating_sub(1));
                }
            }
        }
        self.columns.restore_layout(&state["columns"]);
        if let Some(size) = state["font_size"].as_f64() {
            self.font_size = (size as f32).clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
        }
    }
}

/// One breadcrumb segment: a compact Ghost kit button in monospace at the
/// browser font size. The current (last) segment is emphasised with the accent
/// colour, the others use the primary text colour.
fn breadcrumb_segment(
    ui: &mut egui::Ui,
    label: &str,
    is_last: bool,
    font_size: f32,
    colors: &crate::ui::theme::Colors,
) -> egui::Response {
    let text_color = if is_last {
        colors.accent
    } else {
        colors.text_primary
    };
    ui.add(
        crate::ui::button::KitButton::new(label, colors)
            .kind(crate::ui::button::ButtonKind::Ghost)
            .compact()
            .text_size(font_size)
            .monospace()
            .text_color(text_color),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Breadcrumb segments keep monospace, the browser font size and the
    /// current-segment emphasis that the raw button used to paint.
    #[test]
    fn breadcrumb_segment_keeps_monospace_size_and_current_emphasis() {
        let host = crate::testing::HostHarness::new();
        let colors = host.app.colors;
        let paint = |label: &str, is_last: bool| {
            let mut output = None;
            for frame in 0..2 {
                output = Some(host.app.ctx.run_ui(
                    egui::RawInput {
                        time: Some(frame as f64),
                        ..Default::default()
                    },
                    |ui| {
                        egui::CentralPanel::default().show_inside(ui, |ui| {
                            breadcrumb_segment(ui, label, is_last, 19.0, &colors);
                        });
                    },
                ));
            }
            output
                .unwrap()
                .shapes
                .into_iter()
                .find_map(|s| match s.shape {
                    egui::Shape::Text(t) if t.galley.job.text == label => {
                        let section = &t.galley.job.sections[0];
                        Some((
                            section.format.font_id.clone(),
                            t.override_text_color.unwrap_or(section.format.color),
                        ))
                    }
                    _ => None,
                })
                .expect("segment label")
        };
        let (font, current) = paint("src", true);
        let (_, parent) = paint("src", false);
        assert_eq!(font.size, 19.0, "browser font size");
        assert_eq!(font.family, egui::FontFamily::Monospace, "monospace");
        assert_ne!(current, parent, "current segment is emphasised");
    }
    use egui::{Event, Key, Modifiers, RawInput};
    use helpers::SortDescriptor;

    fn key_event(key: Key, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn run_handle_key(app: &mut FileBrowserView, events: Vec<Event>) -> bool {
        use crate::app::view_trait::KeyDisposition;
        let ctx = egui::Context::default();
        let modifiers = events
            .iter()
            .find_map(|event| match event {
                Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        let raw = RawInput {
            events,
            modifiers,
            ..Default::default()
        };
        let mut consumed = false;
        let _ = ctx.run_ui(raw, |ui| {
            let ctx = ui.ctx();
            let input = crate::app::input_router::PlexiInput::take_from(ctx);
            consumed = app.handle_key(&input) == KeyDisposition::Consumed;
        });
        consumed
    }

    fn classify_events(
        events: Vec<Event>,
        modifiers: Modifiers,
        typing: bool,
    ) -> Option<FileBrowserAction> {
        let ctx = egui::Context::default();
        let raw = RawInput {
            events,
            modifiers,
            ..Default::default()
        };
        let mut action = None;
        let _ = ctx.run_ui(raw, |ui| {
            let input = crate::app::input_router::PlexiInput::take_from(ui.ctx());
            action = classify_key(&input, typing);
        });
        action
    }

    /// The modifiers a row asks for, as a press would carry them.
    fn row_modifiers(row: &ExplorerKey) -> Modifiers {
        match row.mods {
            KeyMods::Cmd { shift } => Modifiers {
                command: true,
                mac_cmd: true,
                shift,
                ..Default::default()
            },
            KeyMods::Ctrl => Modifiers {
                ctrl: true,
                ..Default::default()
            },
            KeyMods::Bare | KeyMods::NoCmd | KeyMods::Any => Modifiers::default(),
        }
    }

    /// Stint 1555: the shortcuts sheet is read from EXPLORER_KEYS, and
    /// classify_key is too. Every row's key, pressed in the row's mode, is
    /// classified as that row's action, so no row is shadowed or dead and the
    /// sheet never lists a key that does something else.
    #[test]
    fn every_explorer_key_row_classifies_to_its_action() {
        for row in EXPLORER_KEYS {
            let typing = row.mode == KeyMode::Typing;
            let modifiers = row_modifiers(row);
            let got = classify_events(vec![key_event(row.key, modifiers)], modifiers, typing);
            assert_eq!(
                got.as_ref(),
                Some(&row.action),
                "{:?} {:?} ({}) does not classify to its row",
                row.mods,
                row.key,
                row.label
            );
        }
    }

    /// The reverse direction: every action a key can trigger has a row, so a
    /// new key binding cannot skip the sheet. The match is exhaustive: a new
    /// FileBrowserAction must be placed on one side or the other here.
    #[test]
    fn every_keyed_explorer_action_has_a_sheet_row() {
        fn keyed(action: &FileBrowserAction) -> bool {
            use FileBrowserAction as A;
            match action {
                // Typed text, not a key.
                A::AppendText(_) => false,
                A::SelectNext
                | A::SelectPrev
                | A::SelectFirst
                | A::SelectLast
                | A::PageDown
                | A::PageUp
                | A::Activate
                | A::NavigateUp
                | A::Backspace
                | A::Escape
                | A::EnterSearch
                | A::EnterPaletteSlash
                | A::TabComplete
                | A::ToggleQuickLook
                | A::ToggleHidden
                | A::SelectAll
                | A::Rename
                | A::Copy
                | A::CopyPath
                | A::Cut
                | A::Paste
                | A::MoveToTrash
                | A::Duplicate
                | A::Back
                | A::Forward => true,
            }
        }
        use FileBrowserAction as A;
        let all = [
            A::SelectNext,
            A::SelectPrev,
            A::SelectFirst,
            A::SelectLast,
            A::PageDown,
            A::PageUp,
            A::Activate,
            A::NavigateUp,
            A::Backspace,
            A::Escape,
            A::EnterSearch,
            A::EnterPaletteSlash,
            A::TabComplete,
            A::ToggleQuickLook,
            A::ToggleHidden,
            A::SelectAll,
            A::Rename,
            A::Copy,
            A::CopyPath,
            A::Cut,
            A::Paste,
            A::MoveToTrash,
            A::Duplicate,
            A::Back,
            A::Forward,
            A::AppendText(String::new()),
        ];
        for action in all.iter().filter(|a| keyed(a)) {
            assert!(
                EXPLORER_KEYS.iter().any(|row| &row.action == action),
                "{action:?} is bound to a key but has no EXPLORER_KEYS row"
            );
        }
        let rows = explorer_shortcut_rows();
        let trash = rows
            .iter()
            .find(|(label, _)| *label == "Move to Trash")
            .expect("the sheet lists Move to Trash");
        assert_eq!(trash.1, vec![vec!["cmd", "backspace"]]);
    }

    fn make_empty_dir_plugin() -> (FileBrowserView, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = FileBrowserView::new(dir.path().to_path_buf());
        (app, dir)
    }

    fn make_populated_dir_plugin() -> (FileBrowserView, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("file.txt"), b"hi").expect("write");
        let app = FileBrowserView::new(dir.path().to_path_buf());
        (app, dir)
    }

    #[test]
    fn details_table_flexes_name_and_progressively_hides_trailing_columns_when_narrow() {
        let (app, _dir) = make_populated_dir_plugin();
        let wide_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(720.0, 24.0));
        let wide_cols = app.details_columns(wide_rect);
        let wide_ids: Vec<ColumnId> = wide_cols.iter().map(|(c, _)| c.id).collect();
        assert_eq!(
            wide_ids,
            vec![ColumnId::Name, ColumnId::Size, ColumnId::Modified]
        );
        let total_wide_w: f32 = wide_cols.iter().map(|(_, r)| r.width()).sum();
        assert!((total_wide_w - 720.0).abs() < 1.0);

        let narrow_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 24.0));
        let narrow_cols = app.details_columns(narrow_rect);
        let narrow_ids: Vec<ColumnId> = narrow_cols.iter().map(|(c, _)| c.id).collect();
        assert_eq!(narrow_ids, vec![ColumnId::Name]);
        assert!((narrow_cols[0].1.width() - 200.0).abs() < 1.0);
    }

    #[test]
    fn inspector_is_explicit_not_width_triggered() {
        let (mut app, _dir) = make_populated_dir_plugin();
        assert!(!app.inspector_open);
        assert!(!app.should_show_inspector(INSPECTOR_MIN_WIDTH));

        app.toggle_inspector();

        assert!(app.inspector_open);
        assert!(app.should_show_inspector(INSPECTOR_MIN_WIDTH));
        assert!(!app.should_show_inspector(INSPECTOR_MIN_WIDTH - 1.0));
    }

    #[test]
    fn browsing_never_queues_cd_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("sub")).expect("mkdir");
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        app.take_pending_commands();

        app.navigate_into(dir.path().join("sub"));
        app.navigate_up();

        let cmds = app.take_pending_commands();
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, ViewCommand::CdRequest { .. })),
            "browsing must not write cd into the linked terminal"
        );
        assert!(!app.should_close);
    }

    #[test]
    fn slash_cd_hands_off_cwd_and_closes() {
        let (mut app, dir) = make_populated_dir_plugin();
        let intent = app.parse_intent("/cd").expect("/cd is an action");
        app.execute_intent(intent).expect("/cd runs");

        assert!(app.should_close);
        let cd_cwd = app
            .take_pending_commands()
            .into_iter()
            .find_map(|c| match c {
                ViewCommand::CdRequest { cwd, .. } => Some(cwd),
                _ => None,
            });
        assert_eq!(
            cd_cwd.as_deref(),
            Some(dir.path().to_string_lossy().as_ref())
        );
    }

    #[test]
    fn space_opens_quick_look_without_opening_file() {
        let (mut app, _dir) = make_file_only_dir_plugin();
        let consumed = run_handle_key(&mut app, vec![key_event(Key::Space, Modifiers::default())]);

        assert!(consumed);
        assert!(app.quick_look_open);
        assert!(app.opened_files.is_empty());
    }

    #[test]
    fn escape_dismisses_quick_look_before_closing_browser() {
        let (mut app, _dir) = make_file_only_dir_plugin();
        run_handle_key(&mut app, vec![key_event(Key::Space, Modifiers::default())]);
        assert!(app.quick_look_open);

        let consumed = run_handle_key(&mut app, vec![key_event(Key::Escape, Modifiers::default())]);

        assert!(consumed);
        assert!(!app.quick_look_open);
        assert!(!app.should_close);
    }

    #[test]
    fn quick_look_captures_host_plugin_shortcuts() {
        let (mut app, _dir) = make_file_only_dir_plugin();
        assert!(!app.keyboard_capture());

        run_handle_key(&mut app, vec![key_event(Key::Space, Modifiers::default())]);

        assert!(app.quick_look_open);
        assert!(app.keyboard_capture());
    }

    // ── Regression tests for issue #926 ──────────────────────────────────────
    // The empty-dir guard previously swallowed Escape, H, and ← without acting.

    #[test]
    fn empty_dir_escape_goes_up() {
        let (mut app, _dir) = make_empty_dir_plugin();
        assert!(app.entries.is_empty());
        let parent = app.cwd.parent().map(|p| p.to_path_buf()).unwrap();
        let consumed = run_handle_key(&mut app, vec![key_event(Key::Escape, Modifiers::default())]);
        assert!(consumed, "Escape must be consumed in empty dir");
        assert_eq!(app.cwd, parent, "Escape goes up one folder in empty dir");
        assert!(!app.should_close, "Escape never closes the Explorer");
    }

    #[test]
    fn empty_dir_arrow_left_navigates_up() {
        let (mut app, _dir) = make_empty_dir_plugin();
        let parent = app.cwd.parent().map(|p| p.to_path_buf()).unwrap();
        let consumed = run_handle_key(
            &mut app,
            vec![key_event(Key::ArrowLeft, Modifiers::default())],
        );
        assert!(consumed, "← must be consumed in empty dir");
        assert_eq!(app.cwd, parent, "← must navigate to parent in empty dir");
    }

    #[test]
    fn empty_dir_backspace_stays_put() {
        let (mut app, _dir) = make_empty_dir_plugin();
        let cwd = app.cwd.clone();
        run_handle_key(
            &mut app,
            vec![key_event(Key::Backspace, Modifiers::default())],
        );
        assert_eq!(app.cwd, cwd, "Backspace only edits filter text");
    }

    #[test]
    fn empty_dir_other_keys_not_consumed() {
        let (mut app, _dir) = make_empty_dir_plugin();
        let consumed = run_handle_key(
            &mut app,
            vec![key_event(Key::ArrowDown, Modifiers::default())],
        );
        assert!(!consumed, "↓ must not be consumed in empty dir");
    }

    // ── Normal mode smoke tests ───────────────────────────────────────────────

    #[test]
    fn normal_mode_escape_goes_up_and_never_closes() {
        let (mut app, dir) = make_populated_dir_plugin();
        run_handle_key(&mut app, vec![key_event(Key::Escape, Modifiers::default())]);
        assert_eq!(Some(app.cwd.as_path()), dir.path().parent());
        assert!(!app.should_close);
    }

    #[test]
    fn normal_mode_slash_enters_palette_and_cmd_f_enters_search() {
        let (mut app, _dir) = make_populated_dir_plugin();
        run_handle_key(&mut app, vec![key_event(Key::Slash, Modifiers::default())]);
        assert!(app.in_palette);
        assert_eq!(app.palette_query, "/");
        run_handle_key(&mut app, vec![key_event(Key::Escape, Modifiers::default())]);
        assert!(!app.in_palette);

        run_handle_key(
            &mut app,
            vec![key_event(
                Key::F,
                Modifiers {
                    command: true,
                    ..Default::default()
                },
            )],
        );
        assert!(app.in_search);
    }

    // ── Search mode smoke tests ───────────────────────────────────────────────

    #[test]
    fn search_escape_exits_search() {
        let (mut app, _dir) = make_populated_dir_plugin();
        app.in_search = true;
        app.search_query = "abc".to_string();
        run_handle_key(&mut app, vec![key_event(Key::Escape, Modifiers::default())]);
        assert!(!app.in_search);
        assert!(
            !app.should_close,
            "Escape in search must not close the browser"
        );
    }

    #[test]
    fn handle_key_has_no_key_pressed_calls() {
        // Structural invariant: all key_pressed calls live in classify_key, not handle_key.
        // This test fails at compile time if violated — it's a documentation check.
        // The real enforcement is: grep the source for key_pressed outside classify_key.
        let src = include_str!("mod.rs");
        let classify_start = src
            .find("fn classify_key")
            .expect("classify_key must exist");
        let handle_key_start = src.find("fn handle_key").expect("handle_key must exist");
        let handle_key_body = &src[handle_key_start..];
        let after_classify = &src[classify_start..handle_key_start];
        // classify_key should contain key_pressed calls (for scroll keys)
        assert!(
            after_classify.contains("key_pressed"),
            "classify_key must contain key_pressed calls"
        );
        // classify_key must also use key_pressed_no_repeat for action/activation keys (Escape, Enter, etc.)
        // scroll keys (ArrowDown, ArrowUp, j, k) still use key_pressed to allow repeating
        assert!(
            after_classify.contains("key_pressed_no_repeat"),
            "classify_key must use key_pressed_no_repeat for action/activation keys"
        );
        // handle_key body must not contain key_pressed calls
        let handle_body_end = handle_key_body[10..]
            .find("fn ")
            .map(|i| i + 10)
            .unwrap_or(handle_key_body.len());
        let handle_body = &handle_key_body[..handle_body_end];
        assert!(
            !handle_body.contains("key_pressed"),
            "handle_key must not contain key_pressed calls — they belong in classify_key"
        );
    }

    #[test]
    fn key_pressed_no_repeat_requires_non_repeat_event() {
        // key_pressed_no_repeat returns false when no events are present.
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(RawInput::default(), |ui| {
            let ctx = ui.ctx();
            let input = crate::app::input_router::PlexiInput::take_from(ctx);
            assert!(!super::key_pressed_no_repeat(&input, Key::ArrowRight));
        });
    }

    #[test]
    fn key_pressed_no_repeat_returns_true_for_fresh_press() {
        // egui marks the first press of a key (repeat=false), so key_pressed_no_repeat
        // must return true for a fresh key press event.
        let ctx = egui::Context::default();
        let raw = RawInput {
            events: vec![key_event(Key::ArrowRight, Modifiers::default())],
            ..Default::default()
        };
        let _ = ctx.run_ui(raw, |ui| {
            let ctx = ui.ctx();
            let input = crate::app::input_router::PlexiInput::take_from(ctx);
            assert!(super::key_pressed_no_repeat(&input, Key::ArrowRight));
        });
    }

    // ── Enter / l / → open non-directory files (#138) ──────────────────────

    fn make_file_only_dir_plugin() -> (FileBrowserView, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("readme.txt"), b"hi").expect("write file");
        let app = FileBrowserView::new(dir.path().to_path_buf());
        (app, dir)
    }

    fn make_mixed_dir_plugin() -> (FileBrowserView, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("subdir")).expect("create subdir");
        std::fs::write(dir.path().join("notes.txt"), b"hi").expect("write file");
        let app = FileBrowserView::new(dir.path().to_path_buf());
        (app, dir)
    }

    fn make_three_file_plugin() -> (FileBrowserView, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("alpha.txt"), b"a").expect("write alpha");
        std::fs::write(dir.path().join("bravo.txt"), b"b").expect("write bravo");
        std::fs::write(dir.path().join("charlie.txt"), b"c").expect("write charlie");
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        app.columns.prefs.sort = SortDescriptor {
            column: ColumnId::Name,
            direction: SortDirection::Asc,
        };
        app.rebuild_entries(None);
        (app, dir)
    }

    #[test]
    fn shift_arrow_extends_selection_range() {
        let (mut app, _dir) = make_three_file_plugin();

        let consumed = run_handle_key(
            &mut app,
            vec![key_event(
                Key::ArrowDown,
                Modifiers {
                    shift: true,
                    ..Default::default()
                },
            )],
        );

        assert!(consumed);
        assert_eq!(app.selected_count(), 2);
        assert!(app
            .selected_paths()
            .iter()
            .any(|p| p.ends_with("alpha.txt")));
        assert!(app
            .selected_paths()
            .iter()
            .any(|p| p.ends_with("bravo.txt")));
    }

    #[test]
    fn command_a_selects_all_visible_entries() {
        let (mut app, _dir) = make_three_file_plugin();

        let consumed = run_handle_key(
            &mut app,
            vec![key_event(
                Key::A,
                Modifiers {
                    command: true,
                    ..Default::default()
                },
            )],
        );

        assert!(consumed);
        assert_eq!(app.selected_count(), 3);
    }

    #[test]
    fn command_d_does_not_duplicate_selected_file() {
        let (mut app, dir) = make_three_file_plugin();

        let consumed = run_handle_key(
            &mut app,
            vec![key_event(
                Key::D,
                Modifiers {
                    command: true,
                    ..Default::default()
                },
            )],
        );

        assert!(!consumed);
        assert!(!dir.path().join("alpha copy.txt").exists());
    }

    fn ctrl_key(key: Key) -> Vec<Event> {
        vec![key_event(
            key,
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
        )]
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    fn duplicate(app: &mut FileBrowserView, paths: &[PathBuf]) -> Vec<PathBuf> {
        app.duplicate_paths(paths.to_vec()).expect("duplicate")
    }

    #[test]
    fn duplicate_names_the_copy_beside_the_file_and_never_overwrites() {
        let (mut app, dir) = make_three_file_plugin();
        let alpha = dir.path().join("alpha.txt");

        let first = duplicate(&mut app, &[alpha.clone()]);
        assert_eq!(first, [dir.path().join("alpha copy.txt")]);
        assert_eq!(std::fs::read(&first[0]).expect("copy"), b"a");

        // The first copy is edited; a second duplicate must leave it alone.
        std::fs::write(&first[0], b"edited").expect("edit copy");
        let second = duplicate(&mut app, &[alpha.clone()]);
        assert_eq!(second, [dir.path().join("alpha copy 2.txt")]);
        let third = duplicate(&mut app, &[alpha.clone()]);
        assert_eq!(third, [dir.path().join("alpha copy 3.txt")]);
        assert_eq!(std::fs::read(&first[0]).expect("copy"), b"edited");
        assert_eq!(std::fs::read(&alpha).expect("source"), b"a");
        // Duplicating a copy names it from the copy, not a copy of a copy.
        let again = duplicate(&mut app, &[first[0].clone()]);
        assert_eq!(again, [dir.path().join("alpha copy copy.txt")]);
    }

    #[test]
    fn duplicate_names_files_without_an_extension_and_dotfiles() {
        let (mut app, dir) = make_three_file_plugin();
        std::fs::write(dir.path().join("Makefile"), b"m").expect("write");
        std::fs::write(dir.path().join(".env"), b"e").expect("write");
        let made = duplicate(
            &mut app,
            &[dir.path().join("Makefile"), dir.path().join(".env")],
        );
        assert_eq!(
            made,
            [
                dir.path().join("Makefile copy"),
                dir.path().join(".env copy")
            ]
        );
    }

    #[test]
    fn duplicate_copies_a_folder_with_its_contents() {
        let (mut app, dir) = make_three_file_plugin();
        let folder = dir.path().join("pics");
        std::fs::create_dir_all(folder.join("inner")).expect("mkdir");
        std::fs::write(folder.join("inner").join("a.png"), b"png").expect("write");

        let made = duplicate(&mut app, &[folder.clone()]);
        assert_eq!(made, [dir.path().join("pics copy")]);
        assert_eq!(
            std::fs::read(dir.path().join("pics copy/inner/a.png")).expect("copied file"),
            b"png"
        );
        let again = duplicate(&mut app, &[folder]);
        assert_eq!(again, [dir.path().join("pics copy 2")]);
    }

    #[test]
    fn duplicate_a_multi_selection_copies_each_and_selects_the_copies() {
        let (mut app, dir) = make_three_file_plugin();
        let sources = vec![dir.path().join("alpha.txt"), dir.path().join("charlie.txt")];

        let made = duplicate(&mut app, &sources);

        assert_eq!(
            made,
            [
                dir.path().join("alpha copy.txt"),
                dir.path().join("charlie copy.txt")
            ]
        );
        assert_eq!(
            names(dir.path()),
            [
                "alpha copy.txt",
                "alpha.txt",
                "bravo.txt",
                "charlie copy.txt",
                "charlie.txt"
            ]
        );
        let mut selected = app.selected_paths();
        selected.sort();
        assert_eq!(selected, made);
    }

    #[test]
    fn duplicate_a_single_file_selects_the_copy() {
        let (mut app, dir) = make_three_file_plugin();
        let made = duplicate(&mut app, &[dir.path().join("bravo.txt")]);
        assert_eq!(app.selected_paths(), made);
    }

    #[test]
    fn duplicate_skips_a_name_taken_after_it_was_chosen() {
        let (mut app, dir) = make_three_file_plugin();
        let alpha = dir.path().join("alpha.txt");
        let taken = dir.path().join("alpha copy.txt");
        let racer = taken.clone();
        let made = app
            .duplicate_paths_with(vec![alpha], &mut |chosen| {
                if chosen == racer {
                    std::fs::write(chosen, b"racer").expect("racer write");
                }
            })
            .expect("duplicate");
        assert_eq!(made, [dir.path().join("alpha copy 2.txt")]);
        assert_eq!(std::fs::read(&taken).expect("racer kept"), b"racer");
    }

    #[test]
    fn ctrl_d_duplicates_the_selection() {
        let (mut app, dir) = make_three_file_plugin();

        let consumed = run_handle_key(&mut app, ctrl_key(Key::D));
        app.settle();

        assert!(consumed);
        assert!(dir.path().join("alpha copy.txt").exists());
    }

    fn history_fixture() -> (FileBrowserView, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        for sub in ["a", "a/b", "c"] {
            std::fs::create_dir_all(dir.path().join(sub)).expect("mkdir");
        }
        (FileBrowserView::new(dir.path().to_path_buf()), dir)
    }

    #[test]
    fn back_and_forward_walk_the_visited_folders() {
        let (mut app, dir) = history_fixture();
        let root = dir.path().to_path_buf();
        assert!(!app.can_go_back() && !app.can_go_forward());

        app.navigate_into(root.join("a"));
        app.navigate_into(root.join("a/b"));
        app.navigate_up();
        assert_eq!(app.cwd, root.join("a"));

        assert!(app.go_back());
        assert_eq!(app.cwd, root.join("a/b"));
        assert!(app.go_back());
        assert_eq!(app.cwd, root.join("a"));
        assert!(app.go_back());
        assert_eq!(app.cwd, root);
        assert!(!app.can_go_back());
        assert!(!app.go_back());

        assert!(app.go_forward());
        assert_eq!(app.cwd, root.join("a"));
        assert!(app.go_forward());
        assert_eq!(app.cwd, root.join("a/b"));
        assert!(app.go_forward());
        assert_eq!(app.cwd, root.join("a"));
        assert!(!app.can_go_forward());
        assert!(!app.go_forward());
    }

    #[test]
    fn a_new_navigation_clears_forward() {
        let (mut app, dir) = history_fixture();
        let root = dir.path().to_path_buf();
        app.navigate_into(root.join("a"));
        assert!(app.go_back());
        assert!(app.can_go_forward());

        app.navigate_into(root.join("c"));

        assert!(!app.can_go_forward());
        assert!(app.go_back());
        assert_eq!(app.cwd, root);
    }

    #[test]
    fn going_back_returns_to_the_row_that_was_selected() {
        let (mut app, dir) = history_fixture();
        let root = dir.path().to_path_buf();
        app.select_path(&root.join("c"));
        app.navigate_into(root.join("c"));
        app.settle();
        assert!(app.go_back());
        app.settle();
        assert_eq!(app.selected_paths(), [root.join("c")]);
    }

    #[test]
    fn ctrl_brackets_go_back_and_forward() {
        let (mut app, dir) = history_fixture();
        let root = dir.path().to_path_buf();
        app.navigate_into(root.join("a"));

        assert!(run_handle_key(&mut app, ctrl_key(Key::OpenBracket)));
        assert_eq!(app.cwd, root);
        assert!(run_handle_key(&mut app, ctrl_key(Key::CloseBracket)));
        assert_eq!(app.cwd, root.join("a"));
    }

    #[test]
    fn ctrl_chords_do_nothing_while_text_is_being_edited() {
        let (mut app, dir) = make_three_file_plugin();
        let before = names(dir.path());
        app.in_search = true;
        run_handle_key(&mut app, ctrl_key(Key::D));
        assert_eq!(names(dir.path()), before);
        app.in_search = false;

        let (mut app, dir) = history_fixture();
        let root = dir.path().to_path_buf();
        app.navigate_into(root.join("a"));
        app.in_search = true;
        run_handle_key(&mut app, ctrl_key(Key::OpenBracket));
        assert_eq!(
            app.cwd,
            root.join("a"),
            "Ctrl+[ must not go back while searching"
        );
        app.in_search = false;
        app.in_palette = true;
        run_handle_key(&mut app, ctrl_key(Key::OpenBracket));
        assert_eq!(
            app.cwd,
            root.join("a"),
            "Ctrl+[ must not go back in the palette"
        );
    }

    #[test]
    fn cmd_brackets_stay_the_hosts_tab_chords() {
        let (mut app, dir) = history_fixture();
        let root = dir.path().to_path_buf();
        app.navigate_into(root.join("a"));
        let cmd = Modifiers {
            command: true,
            ..Default::default()
        };
        assert!(!run_handle_key(
            &mut app,
            vec![key_event(Key::OpenBracket, cmd)]
        ));
        assert_eq!(app.cwd, root.join("a"));
    }

    #[test]
    fn rename_prompt_confirms_selected_file_rename() {
        let (mut app, dir) = make_three_file_plugin();

        app.open_rename_modal();
        app.rename_buffer = "renamed.txt".to_string();
        app.confirm_rename_modal();
        app.settle();

        assert!(!dir.path().join("alpha.txt").exists());
        assert!(dir.path().join("renamed.txt").exists());
        assert!(app.rename_path.is_none());
        assert_eq!(
            app.selected_entry().map(|entry| entry.name.as_str()),
            Some("renamed.txt")
        );
    }

    #[test]
    fn copy_and_paste_selected_file_creates_unique_copy() {
        let (mut app, dir) = make_three_file_plugin();

        app.copy_selected(FileOperation::Copy);
        let created = app.paste_into_current_dir().expect("paste");

        assert_eq!(created.len(), 1);
        assert!(created[0].exists());
        assert_ne!(created[0], dir.path().join("alpha.txt"));
    }

    #[test]
    fn confirmed_trash_moves_selected_file_to_the_system_trash() {
        let dir = tempfile::tempdir().unwrap();
        // Unique name so a leftover in the real Trash can never be mistaken
        // for this run, and so it can be cleared afterwards.
        let name = format!(
            "plexi-0786-trash-{}.txt",
            crate::platform::clock::now_nanos()
        );
        fs::write(dir.path().join(&name), "x").unwrap();
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        app.select_path(&dir.path().join(&name));

        app.request_move_selected_to_trash();
        assert!(app.pending_operation.is_some());
        app.confirm_pending_operation().expect("confirm trash");

        assert!(
            !dir.path().join(&name).exists(),
            "the item left the directory"
        );
        assert!(
            !dir.path().join(".Trash").exists(),
            "no in-project .Trash folder is created"
        );
        assert!(app.pending_operation.is_none());
        #[cfg(target_os = "macos")]
        if let Some(home) = dirs::home_dir() {
            let _ = fs::remove_file(home.join(".Trash").join(&name));
        }
    }

    #[test]
    fn host_external_io_refreshes_browser_with_experiments_off() {
        let _experiments = crate::release::set_test_experiments(&[]);
        let (mut app, dir) = make_three_file_plugin();
        app.select_path(&dir.path().join("bravo.txt"));
        let before = app.entries.len();
        let mut harness = crate::testing::HostHarness::new();
        harness.app.open_builtin_view_pane(
            Box::new(app),
            crate::app::permissions::PluginPermissions::builtin(),
            dir.path().to_path_buf(),
            None,
            Some("split_h"),
            None,
        );
        fn browser(harness: &mut crate::testing::HostHarness) -> &mut FileBrowserView {
            harness
                .app
                .windows
                .iter_mut()
                .flat_map(|w| w.panes.values_mut())
                .find_map(|pane| {
                    let crate::host::pane::ViewRuntime::Builtin(app) =
                        &mut pane.as_view_mut()?.runtime
                    else {
                        return None;
                    };
                    app.as_any_mut().downcast_mut::<FileBrowserView>()
                })
                .unwrap()
        }
        harness.hidden_frame();
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(300),
        ));
        fs::write(dir.path().join("0-from-agent.txt"), "hi").unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            harness.hidden_frame();
            if browser(&mut harness).entries.len() != before {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let app = browser(&mut harness);
        assert_eq!(app.entries.len(), before + 1);
        assert!(app.entries.iter().any(|e| e.name == "0-from-agent.txt"));
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("bravo.txt")
        );
    }

    #[test]
    fn listing_picks_up_files_created_externally() {
        let (mut app, dir) = make_three_file_plugin();
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());
        assert!(!app.service_external(&wake), "arming changes nothing");
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(300),
        ));
        let before = app.entries.len();
        app.select_path(&dir.path().join("bravo.txt"));
        fs::write(dir.path().join("0-from-agent.txt"), "hi").unwrap();

        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline && app.entries.len() == before {
            app.service_external(&wake);
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(app.entries.len(), before + 1);
        assert!(app.entries.iter().any(|e| e.name == "0-from-agent.txt"));
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("bravo.txt"),
            "selection follows the path, not the index"
        );
    }

    #[test]
    fn file_explorer_initial_population_qualifies_entries_and_metadata() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("subfolder")).expect("create subfolder");
        std::fs::write(dir.path().join("alpha.txt"), b"hello alpha").expect("write alpha");
        std::fs::write(dir.path().join("bravo.png"), b"fake png bytes").expect("write bravo");
        std::fs::write(dir.path().join(".hidden.txt"), b"hidden").expect("write hidden");

        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        assert!(app.error.is_none());
        assert_eq!(app.selected, 0);

        // Hidden files skipped by default.
        assert_eq!(app.entries.len(), 3);

        // Enable folders_on_top and name ascending to test deterministic ordering & metadata
        app.columns.prefs.folders_first = true;
        app.columns.prefs.sort = SortDescriptor {
            column: ColumnId::Name,
            direction: SortDirection::Asc,
        };
        app.refresh();
        app.settle();

        assert_eq!(app.entries.len(), 3);
        assert!(
            app.entries[0].is_dir,
            "first entry should be subfolder when folders_on_top is true"
        );
        assert_eq!(app.entries[0].name, "subfolder");
        assert!(app.entries[0].size_bytes.is_none());

        assert!(!app.entries[1].is_dir);
        assert_eq!(app.entries[1].name, "alpha.txt");
        assert_eq!(app.entries[1].size_bytes, Some(11));
        assert_eq!(app.entries[1].extension.as_deref(), Some("txt"));
        assert!(!app.entries[1].is_image);

        assert!(!app.entries[2].is_dir);
        assert_eq!(app.entries[2].name, "bravo.png");
        assert!(app.entries[2].is_image);
        assert_eq!(app.entries[2].extension.as_deref(), Some("png"));

        // Toggle show_hidden
        app.columns.prefs.show_hidden = true;
        app.refresh();
        app.settle();
        assert_eq!(app.entries.len(), 4);
        assert!(app.entries.iter().any(|e| e.name == ".hidden.txt"));
    }

    #[test]
    fn host_external_io_refreshes_browser_in_visible_pass() {
        let _experiments = crate::release::set_test_experiments(&[]);
        let (mut app, dir) = make_three_file_plugin();
        app.select_path(&dir.path().join("bravo.txt"));
        let mut harness = crate::testing::HostHarness::new();
        harness.app.open_builtin_view_pane(
            Box::new(app),
            crate::app::permissions::PluginPermissions::builtin(),
            dir.path().to_path_buf(),
            None,
            Some("split_h"),
            None,
        );
        fn browser(harness: &mut crate::testing::HostHarness) -> &mut FileBrowserView {
            harness
                .app
                .windows
                .iter_mut()
                .flat_map(|w| w.panes.values_mut())
                .find_map(|pane| {
                    let crate::host::pane::ViewRuntime::Builtin(app) =
                        &mut pane.as_view_mut()?.runtime
                    else {
                        return None;
                    };
                    app.as_any_mut().downcast_mut::<FileBrowserView>()
                })
                .unwrap()
        }

        harness.run_frames(1);
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(300),
        ));

        // 1. Create delta.txt
        std::fs::write(dir.path().join("delta.txt"), b"d").unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            harness.run_frames(1);
            if browser(&mut harness).entries.len() == 4 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let app = browser(&mut harness);
        assert_eq!(app.entries.len(), 4);
        assert!(app.entries.iter().any(|e| e.name == "delta.txt"));
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("bravo.txt")
        );

        // 2. Rename charlie.txt -> echo.txt
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(200),
        ));
        std::fs::rename(dir.path().join("charlie.txt"), dir.path().join("echo.txt")).unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            harness.run_frames(1);
            let b = browser(&mut harness);
            if b.entries.iter().any(|e| e.name == "echo.txt")
                && !b.entries.iter().any(|e| e.name == "charlie.txt")
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let app = browser(&mut harness);
        assert!(app.entries.iter().any(|e| e.name == "echo.txt"));
        assert!(!app.entries.iter().any(|e| e.name == "charlie.txt"));
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("bravo.txt")
        );

        // 3. Delete alpha.txt
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(200),
        ));
        std::fs::remove_file(dir.path().join("alpha.txt")).unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            harness.run_frames(1);
            let b = browser(&mut harness);
            if b.entries.len() == 3 && !b.entries.iter().any(|e| e.name == "alpha.txt") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let app = browser(&mut harness);
        assert_eq!(app.entries.len(), 3);
        assert!(!app.entries.iter().any(|e| e.name == "alpha.txt"));
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("bravo.txt")
        );
    }

    #[test]
    fn host_external_io_refreshes_browser_through_create_rename_delete_in_hidden_pass() {
        let _experiments = crate::release::set_test_experiments(&[]);
        let (mut app, dir) = make_three_file_plugin();
        app.select_path(&dir.path().join("bravo.txt"));
        let mut harness = crate::testing::HostHarness::new();
        harness.app.open_builtin_view_pane(
            Box::new(app),
            crate::app::permissions::PluginPermissions::builtin(),
            dir.path().to_path_buf(),
            None,
            Some("split_h"),
            None,
        );
        fn browser(harness: &mut crate::testing::HostHarness) -> &mut FileBrowserView {
            harness
                .app
                .windows
                .iter_mut()
                .flat_map(|w| w.panes.values_mut())
                .find_map(|pane| {
                    let crate::host::pane::ViewRuntime::Builtin(app) =
                        &mut pane.as_view_mut()?.runtime
                    else {
                        return None;
                    };
                    app.as_any_mut().downcast_mut::<FileBrowserView>()
                })
                .unwrap()
        }

        harness.hidden_frame();
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(300),
        ));

        // 1. Create 0-hidden-agent.txt
        std::fs::write(dir.path().join("0-hidden-agent.txt"), "hi").unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            harness.hidden_frame();
            if browser(&mut harness).entries.len() == 4 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let app = browser(&mut harness);
        assert_eq!(app.entries.len(), 4);
        assert!(app.entries.iter().any(|e| e.name == "0-hidden-agent.txt"));
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("bravo.txt")
        );

        // 2. Rename charlie.txt -> renamed-hidden.txt
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(200),
        ));
        std::fs::rename(
            dir.path().join("charlie.txt"),
            dir.path().join("renamed-hidden.txt"),
        )
        .unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            harness.hidden_frame();
            let b = browser(&mut harness);
            if b.entries.iter().any(|e| e.name == "renamed-hidden.txt")
                && !b.entries.iter().any(|e| e.name == "charlie.txt")
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let app = browser(&mut harness);
        assert!(app.entries.iter().any(|e| e.name == "renamed-hidden.txt"));
        assert!(!app.entries.iter().any(|e| e.name == "charlie.txt"));
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("bravo.txt")
        );

        // 3. Delete alpha.txt
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(200),
        ));
        std::fs::remove_file(dir.path().join("alpha.txt")).unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            harness.hidden_frame();
            let b = browser(&mut harness);
            if b.entries.len() == 3 && !b.entries.iter().any(|e| e.name == "alpha.txt") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let app = browser(&mut harness);
        assert_eq!(app.entries.len(), 3);
        assert!(!app.entries.iter().any(|e| e.name == "alpha.txt"));
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("bravo.txt")
        );
    }

    #[test]
    fn host_external_io_refreshes_browser_in_inactive_context() {
        let _experiments = crate::release::set_test_experiments(&[]);
        let (plugin_b, dir_b) = make_three_file_plugin();
        let mut harness = crate::testing::HostHarness::new();

        let ctx_b_id = 2;
        harness.app.router.push(crate::host::context::Context {
            name: "Context B".into(),
            root: dir_b.path().to_path_buf(),
            description: None,
            context_id: ctx_b_id,
            parent_id: None,
            depth: 0,
            parked: false,
        });
        let mut win_b = crate::host::context::Window {
            name: "Context B".into(),
            path: dir_b.path().to_path_buf(),
            tree: egui_tiles::Tree::empty("inactive_context_browser_test"),
            panes: Default::default(),
            focused_pane: None,
            zoomed_pane: None,
            grid_x: 1,
            grid_y: 0,
            window_id: 2,
            context_id: ctx_b_id,
            tree_history: Default::default(),
        };
        let pane_id = harness.app.host.alloc_pane_id();
        let view_pane = crate::host::pane::ViewPane {
            incarnation: Default::default(),
            pip_status: None,
            id: pane_id,
            runtime: crate::host::pane::ViewRuntime::Builtin(Box::new(plugin_b)),
            workspace_root: dir_b.path().to_path_buf(),
            permissions: crate::app::permissions::PluginPermissions::builtin(),
            manifest_id: "file-browser".to_string(),
            name: "Files".to_string(),
            pane_group: None,
            linked_pane_id: None,
            overlay_replaced: None,
            agent: None,
            slots: std::collections::HashMap::new(),
            semantic_state: Default::default(),
        };
        let tile_id = win_b.tree.tiles.insert_pane(pane_id);
        win_b.tree.root = Some(tile_id);
        win_b
            .panes
            .insert(pane_id, crate::host::pane::Pane::View(Box::new(view_pane)))
            .unwrap();
        harness.app.windows.push(win_b);

        // Active context remains Window 0 / Context A
        assert_eq!(harness.app.active_window, 0);

        harness.hidden_frame();
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(300),
        ));

        // External mutation in Context B's directory
        std::fs::write(dir_b.path().join("0-inactive.txt"), "hello").unwrap();

        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            harness.hidden_frame();
            let b = harness.app.windows[1]
                .panes
                .get_mut(&pane_id)
                .and_then(|p| p.as_view_mut())
                .and_then(|a| match &mut a.runtime {
                    crate::host::pane::ViewRuntime::Builtin(app) => {
                        app.as_any_mut().downcast_mut::<FileBrowserView>()
                    }
                    _ => None,
                })
                .unwrap();
            if b.entries.len() == 4 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        let b = harness.app.windows[1]
            .panes
            .get_mut(&pane_id)
            .and_then(|p| p.as_view_mut())
            .and_then(|a| match &mut a.runtime {
                crate::host::pane::ViewRuntime::Builtin(app) => {
                    app.as_any_mut().downcast_mut::<FileBrowserView>()
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(b.entries.len(), 4);
        assert!(b.entries.iter().any(|e| e.name == "0-inactive.txt"));
    }

    #[test]
    fn file_explorer_filter_and_selection_retention_through_mutations() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("apple.txt"), b"apple").unwrap();
        std::fs::write(dir.path().join("banana.txt"), b"banana").unwrap();
        std::fs::write(dir.path().join("cherry.txt"), b"cherry").unwrap();
        std::fs::write(dir.path().join("date.txt"), b"date").unwrap();

        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());
        app.service_external(&wake);

        // Enter search mode with query "an" -> matches banana.txt
        app.enter_search();
        app.search_query = "an".to_string();
        app.refilter();
        assert_eq!(app.search_session.hits().len(), 1);
        assert_eq!(app.search_session.hits()[0].file_name, "banana.txt");
        assert_eq!(
            app.selected_entry_or_hit().map(|e| e.name),
            Some("banana.txt".to_string())
        );

        // 1. Create cantaloupe.txt -> also matches "an"
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(300),
        ));
        std::fs::write(dir.path().join("cantaloupe.txt"), b"cantaloupe").unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            app.service_external(&wake);
            if app.search_session.hits().len() == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(app.search_session.hits().len(), 2);
        assert_eq!(
            app.selected_entry_or_hit().map(|e| e.name),
            Some("banana.txt".to_string())
        );

        // 2. Create fig.txt -> does NOT match "an"
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(200),
        ));
        std::fs::write(dir.path().join("fig.txt"), b"fig").unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            app.service_external(&wake);
            if app.entries.len() == 6 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(app.entries.len(), 6);
        assert_eq!(
            app.search_session.hits().len(),
            2,
            "fig.txt must not match 'an'"
        );
        assert_eq!(
            app.selected_entry_or_hit().map(|e| e.name),
            Some("banana.txt".to_string())
        );

        // 3. Delete banana.txt (the currently selected hit)
        std::thread::sleep(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(200),
        ));
        std::fs::remove_file(dir.path().join("banana.txt")).unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            app.service_external(&wake);
            if app.search_session.hits().len() == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(app.search_session.hits().len(), 1);
        assert_eq!(app.search_session.hits()[0].file_name, "cantaloupe.txt");
        assert_eq!(
            app.selected_entry_or_hit().map(|e| e.name),
            Some("cantaloupe.txt".to_string())
        );
    }

    #[test]
    fn file_explorer_handles_watcher_failure_and_deleted_directory_gracefully() {
        let temp = tempfile::tempdir().expect("tempdir");
        let deleted_sub = temp.path().join("sub_to_delete");
        std::fs::create_dir(&deleted_sub).unwrap();
        std::fs::write(deleted_sub.join("file.txt"), b"hello").unwrap();

        let mut app = FileBrowserView::new(deleted_sub.clone());
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());
        app.service_external(&wake);
        assert_eq!(app.entries.len(), 1);
        assert!(app.listing_error.is_none());

        // Delete the directory while the explorer is open
        std::fs::remove_dir_all(&deleted_sub).unwrap();

        // Trigger refresh
        app.refresh_after_external_change();
        app.settle();
        assert!(
            app.entries.is_empty(),
            "entries must be cleared when directory is deleted"
        );
        assert!(
            app.listing_error.is_some(),
            "error message must be set for deleted directory"
        );

        // Subsequent service_external calls must not panic
        let _ = app.service_external(&wake);

        // Nonexistent path on startup
        let nonexistent = temp.path().join("does_not_exist");
        let mut app2 = FileBrowserView::new(nonexistent);
        assert!(app2.listing_error.is_some());
        assert!(app2.entries.is_empty());
        let _ = app2.service_external(&wake);
    }

    #[test]
    fn file_explorer_cli_key_drives_selection_and_navigation() {
        let _experiments = crate::release::set_test_experiments(&[]);
        let (app, dir) = make_three_file_plugin();
        let mut harness = crate::testing::HostHarness::new();
        harness.app.open_builtin_view_pane(
            Box::new(app),
            crate::app::permissions::PluginPermissions::builtin(),
            dir.path().to_path_buf(),
            None,
            Some("split_h"),
            None,
        );
        let pane_id = *harness.app.windows[harness.app.active_window]
            .panes
            .keys()
            .next()
            .unwrap();

        fn browser_selected(harness: &mut crate::testing::HostHarness) -> usize {
            harness
                .app
                .windows
                .iter_mut()
                .flat_map(|w| w.panes.values_mut())
                .find_map(|pane| {
                    let crate::host::pane::ViewRuntime::Builtin(app) =
                        &mut pane.as_view_mut()?.runtime
                    else {
                        return None;
                    };
                    let b = app.as_any_mut().downcast_mut::<FileBrowserView>()?;
                    Some(b.selected)
                })
                .unwrap()
        }

        harness.run_frames(1);
        assert_eq!(browser_selected(&mut harness), 0);

        // Drive Down arrow via HostRequest::KeyPane (the socket IPC for `plexi pane key <id> down`)
        harness.inject_ipc(plexi_protocol::HostRequest::KeyPane {
            pane_id,
            key: "down".into(),
            response_file: None,
        });
        harness.run_frames(2);
        assert_eq!(browser_selected(&mut harness), 1);

        // Drive Up arrow via KeyPane
        harness.inject_ipc(plexi_protocol::HostRequest::KeyPane {
            pane_id,
            key: "up".into(),
            response_file: None,
        });
        harness.run_frames(2);
        assert_eq!(browser_selected(&mut harness), 0);
    }

    #[test]
    fn text_preview_request_defers_the_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        fs::write(&first, "First preview").expect("write first preview");
        fs::write(&second, "Second preview").expect("write second preview");
        let mut browser = FileBrowserView::new(dir.path().to_path_buf());
        browser.ensure_text_preview(&first);
        assert!(
            browser.text_preview.is_none(),
            "request read the file synchronously"
        );

        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());
        browser.service_external(&wake);
        browser.ensure_text_preview(&second);
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        loop {
            browser.service_external(&wake);
            if let Some(preview) = &browser.text_preview {
                assert_eq!(preview.body, "Second preview");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no preview was delivered");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn enter_on_file_opens_file_and_browser_stays_open() {
        let (mut app, _dir) = make_file_only_dir_plugin();
        assert!(
            !app.entries.is_empty(),
            "entries must be populated after new()"
        );
        assert!(
            !app.entries[0].is_dir,
            "first entry must be a file (no dirs in fixture)"
        );
        let consumed = run_handle_key(&mut app, vec![key_event(Key::Enter, Modifiers::default())]);
        assert!(consumed, "Enter on a file must be consumed");
        assert_eq!(
            app.opened_files.len(),
            1,
            "Enter on a file must call open_file"
        );
        assert!(
            app.opened_files[0].ends_with("readme.txt"),
            "must open the selected file"
        );
        assert!(
            !app.should_close,
            "browser must stay open after opening a file"
        );
    }

    /// Regression for stint 0351: `plexi pane key <id> enter` must drive the
    /// same `handle_key` → `open_file` path a physical Enter press takes. In
    /// prod, `open_file` hands the path to the host's `OpenArtifact` resolver
    /// (`open_file_in_view`, #2283) — that resolver has its own coverage; this
    /// test proves the CLI key-string vocabulary reaches it for a selected
    /// media file.
    #[test]
    fn cli_key_string_enter_opens_selected_media_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("clip.mp4"), b"not a real video").expect("write");
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        assert!(!app.entries[0].is_dir, "fixture must select the media file");

        let raw = crate::app::key_str_to_egui_raw_input("enter")
            .expect("CLI key string 'enter' must map to an egui event");
        let ctx = egui::Context::default();
        let mut consumed = false;
        let _ = ctx.run_ui(raw, |ui| {
            let ctx = ui.ctx();
            let input = crate::app::input_router::PlexiInput::take_from(ctx);
            consumed = app.handle_key(&input) == crate::app::view_trait::KeyDisposition::Consumed;
        });

        assert!(consumed, "injected Enter must be consumed by the plugin");
        assert_eq!(
            app.opened_files.len(),
            1,
            "injected Enter must reach open_file for the selected media file"
        );
        assert!(app.opened_files[0].ends_with("clip.mp4"));
    }

    #[test]
    fn arrow_right_on_file_opens_file() {
        let (mut app, _dir) = make_file_only_dir_plugin();
        let consumed = run_handle_key(
            &mut app,
            vec![key_event(Key::ArrowRight, Modifiers::default())],
        );
        assert!(consumed);
        assert_eq!(app.opened_files.len(), 1, "→ on a file must call open_file");
    }

    #[test]
    fn enter_on_dir_navigates_not_opens() {
        let (mut app, dir) = make_mixed_dir_plugin();
        app.select_path(&dir.path().join("subdir"));
        assert!(
            app.selected_entry().is_some_and(|e| e.is_dir),
            "selected entry must be the subdirectory"
        );
        let consumed = run_handle_key(&mut app, vec![key_event(Key::Enter, Modifiers::default())]);
        assert!(consumed);
        assert!(
            app.opened_files.is_empty(),
            "Enter on a dir must navigate, not open_file"
        );
    }

    #[test]
    fn search_enter_on_file_queues_open_and_keeps_search_pending() {
        let (mut app, _dir) = make_file_only_dir_plugin();
        // enter search mode via Cmd+F
        run_handle_key(
            &mut app,
            vec![key_event(
                Key::F,
                Modifiers {
                    command: true,
                    ..Default::default()
                },
            )],
        );
        assert!(app.in_search, "Cmd+F must enter search mode");
        // press Enter to open the (only) filtered result
        let consumed = run_handle_key(&mut app, vec![key_event(Key::Enter, Modifiers::default())]);
        assert!(consumed);
        assert_eq!(
            app.opened_files.len(),
            1,
            "Enter in search mode on a file must call open_file"
        );
        assert!(app.in_search, "search must stay active during the guard check");
    }

    // ── Search mode: letter keys must append to query, not fire vim actions ──
    // Regression tests for issue #258.

    #[test]
    fn search_mode_j_appends_to_query() {
        let (mut app, _dir) = make_populated_dir_plugin();
        app.in_search = true;
        app.refilter();
        run_handle_key(
            &mut app,
            vec![
                key_event(Key::J, Modifiers::default()),
                egui::Event::Text("j".to_string()),
            ],
        );
        assert_eq!(
            app.search_query, "j",
            "J in search mode must append to query"
        );
    }

    #[test]
    fn search_mode_k_appends_to_query() {
        let (mut app, _dir) = make_populated_dir_plugin();
        app.in_search = true;
        app.refilter();
        run_handle_key(
            &mut app,
            vec![
                key_event(Key::K, Modifiers::default()),
                egui::Event::Text("k".to_string()),
            ],
        );
        assert_eq!(
            app.search_query, "k",
            "K in search mode must append to query"
        );
    }

    #[test]
    fn serialized_state_keeps_layout_and_leaves_preferences_to_the_config() {
        let (mut app, _dir) = make_populated_dir_plugin();
        app.columns.prefs.toggle_sort(ColumnId::Size);
        app.columns.prefs.set_column_visible(ColumnId::Created, true);
        app.columns.prefs.folders_first = true;
        app.columns.prefs.show_hidden = true;
        app.columns.resize_column(ColumnId::Name, 344.0);
        app.columns.move_column(ColumnId::Created, -1);

        let mut state = app.serialize_state().expect("state");
        let columns = state["columns"].as_object().expect("columns");
        assert_eq!(columns.keys().collect::<Vec<_>>(), ["columns"]);
        for column in columns["columns"].as_array().expect("column list") {
            let keys: Vec<_> = column.as_object().expect("column").keys().collect();
            assert_eq!(keys, ["id", "width"]);
        }

        // A state an older build saved still carries the preference fields.
        state["columns"]["show_hidden"] = true.into();
        state["columns"]["folders_on_top"] = true.into();
        let mut restored = FileBrowserView::new(app.cwd.clone());
        restored.restore_state(&state);

        assert_eq!(restored.columns.prefs, ExplorerPrefs::default());
        assert_eq!(
            restored
                .columns
                .columns
                .iter()
                .find(|column| column.id == ColumnId::Name)
                .map(|column| column.width),
            Some(344.0)
        );
        let created_index = restored
            .columns
            .columns
            .iter()
            .position(|column| column.id == ColumnId::Created)
            .expect("created column");
        let modified_index = restored
            .columns
            .columns
            .iter()
            .position(|column| column.id == ColumnId::Modified)
            .expect("modified column");
        assert!(created_index < modified_index);
    }

    /// Both dotfiles and dot-directories stay hidden until `show_hidden` is enabled.
    #[test]
    fn show_hidden_toggle_filters_all_dot_entries_including_dot_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("visible.txt"), b"v").expect("write visible");
        std::fs::write(dir.path().join(".hidden"), b"h").expect("write hidden");
        std::fs::create_dir(dir.path().join(".config")).expect("create dot directory");
        let mut app = FileBrowserView::new(dir.path().to_path_buf());

        assert!(!app.columns.prefs.show_hidden, "hidden files are off by default");
        assert!(app.entries.iter().any(|e| e.name == "visible.txt"));
        assert!(
            !app.entries.iter().any(|e| e.name == ".hidden"),
            "dotfile must be filtered out while show_hidden is off"
        );
        assert!(
            !app.entries.iter().any(|e| e.name == ".config"),
            "dot directory must also be filtered out while show_hidden is off"
        );

        let consumed = run_handle_key(
            &mut app,
            vec![key_event(
                Key::Period,
                Modifiers {
                    command: true,
                    shift: true,
                    ..Default::default()
                },
            )],
        );
        assert!(consumed, "Cmd+Shift+. must toggle show_hidden");
        assert!(app.columns.prefs.show_hidden);
        assert!(app.entries.iter().any(|e| e.name == "visible.txt"));
        assert!(
            app.entries.iter().any(|e| e.name == ".hidden"),
            "dotfile must appear once show_hidden is on"
        );
        assert!(
            app.entries.iter().any(|e| e.name == ".config" && e.is_dir),
            "dot directory must appear once show_hidden is on"
        );

        run_handle_key(
            &mut app,
            vec![key_event(
                Key::Period,
                Modifiers {
                    command: true,
                    shift: true,
                    ..Default::default()
                },
            )],
        );
        assert!(!app.columns.prefs.show_hidden);
        assert!(
            !app.entries.iter().any(|e| e.name == ".hidden"),
            "dotfile must be filtered again once show_hidden is toggled back off"
        );
        assert!(
            !app.entries.iter().any(|e| e.name == ".config"),
            "dot directory must be filtered again when show_hidden is toggled back off"
        );
    }

    #[test]
    fn relisting_rebuilds_search_indices_after_sort_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("aaa.txt"), b"a").expect("write a");
        std::fs::write(dir.path().join("bbb.txt"), b"b").expect("write b");
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        app.columns.prefs.sort = SortDescriptor {
            column: ColumnId::Name,
            direction: SortDirection::Asc,
        };
        app.refresh();
        app.settle();
        app.in_search = true;
        app.search_query = "b".to_string();
        app.refilter();
        assert_eq!(
            app.selected_entry().map(|entry| entry.name.as_str()),
            Some("bbb.txt")
        );

        app.columns.prefs.sort = SortDescriptor {
            column: ColumnId::Name,
            direction: SortDirection::Desc,
        };
        app.refresh();
        app.settle();

        assert_eq!(
            app.selected_entry().map(|entry| entry.name.as_str()),
            Some("bbb.txt"),
            "search indices must follow the refreshed entry order"
        );
    }

    #[test]
    fn details_columns_keep_enabled_columns_reachable_when_wide() {
        let (mut app, _dir) = make_populated_dir_plugin();
        for id in ColumnId::ALL {
            app.columns.prefs.set_column_visible(id, true);
        }
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, DETAILS_HEADER_H));
        let columns = app.details_columns(rect);

        assert_eq!(columns.len(), ColumnId::ALL.len());
        for (column, cell) in columns {
            assert!(
                cell.width() > 0.0,
                "{} column should remain reachable",
                column.id.key()
            );
        }
    }

    #[test]
    fn search_mode_r_appends_to_query() {
        let (mut app, _dir) = make_populated_dir_plugin();
        app.in_search = true;
        app.refilter();
        run_handle_key(
            &mut app,
            vec![
                key_event(Key::R, Modifiers::default()),
                egui::Event::Text("r".to_string()),
            ],
        );
        assert_eq!(
            app.search_query, "r",
            "R in search mode must append to query"
        );
    }

    /// Poll the real search worker until its final phase for the current query
    /// has been applied and `done` holds.
    fn settle_search(
        app: &mut FileBrowserView,
        wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
        done: impl Fn(&FileBrowserView) -> bool,
    ) {
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            let _ = app.service_external(wake);
            if !app.search_session.is_scanning() && done(app) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        panic!(
            "search worker did not settle for query {:?}",
            app.search_query
        );
    }

    fn selected_hit_name(app: &FileBrowserView) -> Option<String> {
        app.selected_search_hit().map(|hit| hit.file_name.clone())
    }

    /// Two shallow hits are scored on the UI thread first; the worker's deep
    /// walk then ranks an exact nested match above both. A file the user moved
    /// to before that update must stay selected, not the row now at its index.
    fn make_reranking_search_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("my_alpha.md"), b"x").expect("write my_alpha.md");
        std::fs::write(dir.path().join("xalpha.md"), b"x").expect("write xalpha.md");
        std::fs::create_dir_all(dir.path().join("sub")).expect("mkdir sub");
        std::fs::write(dir.path().join("sub").join("alpha"), b"x").expect("write sub/alpha");
        dir
    }

    #[test]
    fn search_selection_keeps_its_file_when_async_results_rerank() {
        let dir = make_reranking_search_dir();
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());

        run_handle_key(&mut app, vec![Event::Text("alpha".to_string())]);
        assert!(app.in_search);
        let immediate: Vec<String> = app
            .search_session
            .hits()
            .iter()
            .map(|hit| hit.file_name.clone())
            .collect();
        assert_eq!(
            immediate,
            vec!["my_alpha.md".to_string(), "xalpha.md".to_string()],
            "the synchronous shallow phase scores only the current directory"
        );

        run_handle_key(
            &mut app,
            vec![key_event(Key::ArrowDown, Modifiers::default())],
        );
        assert_eq!(selected_hit_name(&app).as_deref(), Some("xalpha.md"));

        settle_search(&mut app, &wake, |app| {
            app.search_session
                .hits()
                .first()
                .is_some_and(|hit| hit.file_name == "alpha")
        });

        assert_eq!(
            selected_hit_name(&app).as_deref(),
            Some("xalpha.md"),
            "a background rerank must not move the selection to another file"
        );
    }

    #[test]
    fn unchosen_search_selection_follows_the_top_result_through_async_reranks() {
        let dir = make_reranking_search_dir();
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());

        run_handle_key(&mut app, vec![Event::Text("alpha".to_string())]);
        assert_eq!(selected_hit_name(&app).as_deref(), Some("my_alpha.md"));

        settle_search(&mut app, &wake, |app| {
            app.search_session
                .hits()
                .first()
                .is_some_and(|hit| hit.file_name == "alpha")
        });
        assert_eq!(
            selected_hit_name(&app).as_deref(),
            Some("alpha"),
            "before the user chooses a row, the selection is the best result"
        );
    }

    #[test]
    fn search_query_change_releases_the_chosen_result() {
        let dir = make_reranking_search_dir();
        let mut app = FileBrowserView::new(dir.path().to_path_buf());

        run_handle_key(&mut app, vec![Event::Text("alpha".to_string())]);
        run_handle_key(
            &mut app,
            vec![key_event(Key::ArrowDown, Modifiers::default())],
        );
        assert_eq!(app.search_pinned_path, Some(dir.path().join("xalpha.md")));

        run_handle_key(&mut app, vec![Event::Text(".md".to_string())]);
        assert_eq!(app.search_pinned_path, None);
        assert_eq!(app.selected, 0);
        assert_eq!(selected_hit_name(&app).as_deref(), Some("my_alpha.md"));
    }

    #[test]
    fn search_selection_falls_back_to_the_top_result_when_its_file_leaves() {
        let dir = make_reranking_search_dir();
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        run_handle_key(&mut app, vec![Event::Text("alpha".to_string())]);
        app.selected = 1;
        app.search_pinned_path = Some(dir.path().join("deleted_alpha.md"));
        app.pending_scroll = false;

        app.apply_search_results_update();

        assert_eq!(app.selected, 0);
        assert_eq!(app.search_pinned_path, None);
        assert!(
            app.pending_scroll,
            "the new action target is scrolled into view"
        );
    }

    #[test]
    fn arrow_down_still_selects_next_in_search() {
        let (mut app, _dir) = make_populated_dir_plugin();
        // add a second file so there's something to move to
        std::fs::write(app.cwd.join("other.txt"), b"x").expect("write");
        app.refresh();
        app.settle();
        app.in_search = true;
        app.refilter();
        assert!(
            app.search_indices.len() >= 2,
            "need at least 2 entries for this test"
        );
        let before = app.selected;
        run_handle_key(
            &mut app,
            vec![key_event(Key::ArrowDown, Modifiers::default())],
        );
        assert_eq!(
            app.selected,
            before + 1,
            "↓ must still move selection in search mode"
        );
        assert_eq!(app.search_query, "", "↓ must not append to query");
    }

    #[test]
    fn adjust_font_size_scales_metrics_clamps_and_persists_in_state() {
        let (mut app, _dir) = make_populated_dir_plugin();
        let default_row_h = app.row_height();
        let default_header_h = app.header_height();
        assert_eq!(app.font_size, style::TEXT_HINT);

        app.adjust_font_size(4.0);
        assert_eq!(app.font_size, style::TEXT_HINT + 4.0);
        assert!(app.row_height() > default_row_h);
        assert!(app.header_height() > default_header_h);

        let state = app.serialize_state().expect("serialize");
        let mut restored = FileBrowserView::new(app.cwd.clone());
        restored.restore_state(&state);
        assert_eq!(restored.font_size, style::TEXT_HINT + 4.0);

        app.adjust_font_size(-100.0);
        assert_eq!(app.font_size, FONT_SIZE_MIN);
        app.adjust_font_size(100.0);
        assert_eq!(app.font_size, FONT_SIZE_MAX);
    }

    #[test]
    fn empty_dir_supports_new_folder_and_paste() {
        let (mut src_plugin, _src_dir) = make_three_file_plugin();
        src_plugin.copy_selected(FileOperation::Copy);
        let clipboard = src_plugin.operation_clipboard.clone();

        let (mut empty_plugin, empty_dir) = make_empty_dir_plugin();
        empty_plugin.operation_clipboard = clipboard;
        assert!(empty_plugin.entries.is_empty());

        let consumed_paste = run_handle_key(
            &mut empty_plugin,
            vec![key_event(
                Key::V,
                Modifiers {
                    command: true,
                    ..Default::default()
                },
            )],
        );
        assert!(consumed_paste, "Cmd+V must work in an empty directory");
        empty_plugin.settle();
        assert!(empty_dir.path().join("alpha.txt").exists());

        let (mut empty_app2, empty_dir2) = make_empty_dir_plugin();
        run_handle_key(
            &mut empty_app2,
            vec![key_event(Key::Slash, Modifiers::NONE)],
        );
        let consumed_mkdir = run_handle_key(
            &mut empty_app2,
            vec![
                Event::Text("new folder created_dir".to_string()),
                key_event(Key::Enter, Modifiers::default()),
            ],
        );
        assert!(consumed_mkdir);
        assert!(empty_dir2.path().join("created_dir").is_dir());
    }

    #[test]
    fn slash_reveal_and_open_with_default_emit_os_modes() {
        use plexi_protocol::ArtifactOpenMode;

        let (mut app, dir) = make_file_only_dir_plugin();
        app.take_pending_commands();
        let target = dir.path().join("readme.txt").display().to_string();
        for (query, expected_mode) in [
            ("reveal", ArtifactOpenMode::RevealInFinder),
            ("open-default", ArtifactOpenMode::OpenWithDefault),
        ] {
            run_handle_key(&mut app, vec![key_event(Key::Slash, Modifiers::NONE)]);
            let consumed = run_handle_key(
                &mut app,
                vec![
                    Event::Text(query.to_string()),
                    key_event(Key::Enter, Modifiers::NONE),
                ],
            );
            assert!(consumed);
            let cmds = app.take_pending_commands();
            assert!(matches!(
                cmds.as_slice(),
                [ViewCommand::OpenArtifact { path, mode, .. }]
                    if path == &target && *mode == expected_mode
            ));
        }
    }

    #[test]
    fn copy_and_paste_preserves_extension_before_copy_suffix() {
        let (mut app, dir) = make_three_file_plugin();
        app.copy_selected(FileOperation::Copy);

        let first = app.paste_into_current_dir().expect("first paste");
        assert_eq!(first, vec![dir.path().join("alpha 1.txt")]);

        let second = app.paste_into_current_dir().expect("second paste");
        assert_eq!(second, vec![dir.path().join("alpha 2.txt")]);
    }

    /// Pasting a folder into itself or one of its descendants is refused
    /// before anything is created; copying would otherwise recurse into its
    /// own output.
    #[test]
    fn pasting_a_folder_into_itself_or_a_descendant_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("folder");
        let sub = folder.join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir folder/sub");
        std::fs::write(folder.join("keep.txt"), b"k").expect("write keep");

        for (cwd, operation) in [
            (folder.clone(), FileOperation::Copy),
            (sub.clone(), FileOperation::Copy),
            (sub.clone(), FileOperation::Cut),
        ] {
            let mut app = FileBrowserView::new(cwd.clone());
            app.operation_clipboard = Some(FileOperationClipboard {
                operation,
                paths: vec![folder.clone()],
            });

            let err = app
                .paste_into_current_dir()
                .expect_err("pasting a folder into itself must be refused");

            assert!(err.contains("into itself"), "{err}");
            let mut folder_entries: Vec<String> = std::fs::read_dir(&folder)
                .expect("read folder")
                .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
                .collect();
            folder_entries.sort();
            assert_eq!(
                folder_entries,
                vec!["keep.txt".to_string(), "sub".to_string()],
                "{operation:?} into {} created entries",
                cwd.display()
            );
            assert_eq!(
                std::fs::read_dir(&sub).expect("read sub").count(),
                0,
                "{operation:?} into {} created entries",
                cwd.display()
            );
        }
    }

    // ── Stint 1468: a failed paste or cut cleans up and reports ────────────
    // Every path below lives in a `tempfile` directory; the failure is forced
    // by an unreadable file (copy) or a source removed after the cut (move).

    /// Make `path` unreadable for the rest of the test; restores on drop so
    /// the temp dir can be deleted.
    #[cfg(unix)]
    struct Unreadable(PathBuf);

    #[cfg(unix)]
    impl Unreadable {
        fn new(path: PathBuf) -> Self {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
                .expect("chmod 000");
            Self(path)
        }
    }

    #[cfg(unix)]
    impl Drop for Unreadable {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
        }
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A folder copy that fails partway removes the half-built copy it made
    /// and says so; the source and everything else are untouched.
    #[cfg(unix)]
    #[test]
    fn failed_folder_copy_removes_its_partial_copy() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        let folder = src.path().join("folder");
        std::fs::create_dir(&folder).expect("mkdir");
        std::fs::write(folder.join("a.txt"), b"a").expect("write a");
        std::fs::write(folder.join("b.txt"), b"b").expect("write b");
        let _lock = Unreadable::new(folder.join("b.txt"));
        std::fs::write(dst.path().join("keep.txt"), b"k").expect("write keep");

        let mut app = FileBrowserView::new(dst.path().to_path_buf());
        app.operation_clipboard = Some(FileOperationClipboard {
            operation: FileOperation::Copy,
            paths: vec![folder.clone()],
        });
        let err = app.paste_into_current_dir().expect_err("copy must fail");

        assert_eq!(
            names_in(dst.path()),
            vec!["keep.txt"],
            "partial copy removed"
        );
        assert!(err.contains("Removed the partial copy"), "{err}");
        assert_eq!(
            names_in(&folder),
            vec!["a.txt", "b.txt"],
            "source untouched"
        );
    }

    /// The cleanup only removes what this paste created: a dangling symlink
    /// already holding the folder's name is skipped by the name choice and
    /// survives the failed copy and its cleanup.
    #[cfg(unix)]
    #[test]
    fn failed_copy_never_removes_an_entry_it_did_not_create() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        let folder = src.path().join("folder");
        std::fs::create_dir(&folder).expect("mkdir");
        std::fs::write(folder.join("b.txt"), b"b").expect("write b");
        let _lock = Unreadable::new(folder.join("b.txt"));
        let dangling = dst.path().join("folder");
        std::os::unix::fs::symlink(dst.path().join("gone"), &dangling).expect("symlink");

        let mut app = FileBrowserView::new(dst.path().to_path_buf());
        app.operation_clipboard = Some(FileOperationClipboard {
            operation: FileOperation::Copy,
            paths: vec![folder.clone()],
        });
        let err = app.paste_into_current_dir().expect_err("copy must fail");

        assert!(err.contains("folder 1"), "copied under a fresh name: {err}");
        assert_eq!(
            names_in(dst.path()),
            vec!["folder"],
            "only the partial copy removed"
        );
        assert!(std::fs::symlink_metadata(&dangling)
            .expect("the existing link survives")
            .file_type()
            .is_symlink());
    }

    /// Paste one `source` with `op`, letting `race` create something at the
    /// chosen name between the choice and the write (stint 1496).
    fn paste_racing(
        dst: &Path,
        source: PathBuf,
        op: FileOperation,
        mut race: impl FnMut(&Path),
    ) -> Result<Vec<PathBuf>, String> {
        let mut app = FileBrowserView::new(dst.to_path_buf());
        app.operation_clipboard = Some(FileOperationClipboard {
            operation: op,
            paths: vec![source],
        });
        let mut raced = false;
        app.paste_into_current_dir_with(&mut |target: &Path| {
            if !raced {
                raced = true;
                race(target);
            }
        })
    }

    /// Stint 1496: a file that appears at the chosen name before the copy is
    /// neither truncated nor replaced; the paste lands under the next name.
    #[test]
    fn copy_never_overwrites_a_file_that_appears_at_the_chosen_name() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        std::fs::write(src.path().join("doc.txt"), b"mine").expect("write source");
        let pasted = paste_racing(
            dst.path(),
            src.path().join("doc.txt"),
            FileOperation::Copy,
            |target| {
                std::fs::write(target, b"theirs").expect("racer writes");
            },
        )
        .expect("paste lands under the next name");
        assert_eq!(
            std::fs::read(dst.path().join("doc.txt")).unwrap(),
            b"theirs"
        );
        assert_eq!(pasted, vec![dst.path().join("doc 1.txt")]);
        assert_eq!(
            std::fs::read(dst.path().join("doc 1.txt")).unwrap(),
            b"mine"
        );
    }

    /// Same for a symlink at the chosen name: its target is untouched.
    #[cfg(unix)]
    #[test]
    fn copy_never_writes_through_a_symlink_that_appears_at_the_chosen_name() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        let victim = src.path().join("victim.txt");
        std::fs::write(&victim, b"precious").expect("write victim");
        std::fs::write(src.path().join("doc.txt"), b"mine").expect("write source");
        paste_racing(
            dst.path(),
            src.path().join("doc.txt"),
            FileOperation::Copy,
            |target| {
                std::os::unix::fs::symlink(&victim, target).expect("racer links");
            },
        )
        .expect("paste lands under the next name");
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert_eq!(
            std::fs::read_link(dst.path().join("doc.txt")).unwrap(),
            victim
        );
        assert_eq!(
            std::fs::read(dst.path().join("doc 1.txt")).unwrap(),
            b"mine"
        );
    }

    /// A cut onto a name that appeared in the window does not replace it.
    #[test]
    fn cut_never_replaces_a_file_that_appears_at_the_chosen_name() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        std::fs::write(src.path().join("doc.txt"), b"mine").expect("write source");
        paste_racing(
            dst.path(),
            src.path().join("doc.txt"),
            FileOperation::Cut,
            |target| {
                std::fs::write(target, b"theirs").expect("racer writes");
            },
        )
        .expect("cut lands under the next name");
        assert_eq!(
            std::fs::read(dst.path().join("doc.txt")).unwrap(),
            b"theirs"
        );
        assert_eq!(
            std::fs::read(dst.path().join("doc 1.txt")).unwrap(),
            b"mine"
        );
        assert!(!src.path().join("doc.txt").exists(), "the source moved");
    }

    /// Stint 1496: renaming onto a name that exists fails and replaces
    /// nothing; the source keeps its name and the user is told why.
    #[test]
    fn rename_onto_an_existing_name_replaces_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.txt"), b"mine").expect("write a");
        std::fs::write(dir.path().join("b.txt"), b"theirs").expect("write b");
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        app.rename_path = Some(dir.path().join("a.txt"));
        let err = app
            .rename_selected("b.txt")
            .expect_err("a taken name must not be replaced");
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), b"theirs");
        assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap(), b"mine");
    }

    /// A case-only rename on a case-insensitive volume names the source
    /// itself, so it still renames (it replaces nothing).
    #[cfg(target_os = "macos")]
    #[test]
    fn case_only_rename_still_renames() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("note.txt"), b"mine").expect("write");
        let case_insensitive = dir.path().join("NOTE.txt").exists();
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        app.rename_path = Some(dir.path().join("note.txt"));
        app.rename_selected("Note.txt").expect("case-only rename");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        if case_insensitive {
            assert_eq!(names, vec!["Note.txt".to_string()]);
        }
        assert_eq!(std::fs::read(dir.path().join("Note.txt")).unwrap(), b"mine");
    }

    /// A cut onto an empty folder that appears at the chosen name does not
    /// replace it: a plain rename would, for a folder source.
    #[test]
    fn cut_never_replaces_an_empty_folder_that_appears_at_the_chosen_name() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        std::fs::create_dir(src.path().join("proj")).expect("mkdir source");
        std::fs::write(src.path().join("proj").join("a.txt"), b"mine").expect("write");
        paste_racing(
            dst.path(),
            src.path().join("proj"),
            FileOperation::Cut,
            |target| {
                std::fs::create_dir(target).expect("racer makes an empty folder");
            },
        )
        .expect("cut lands under the next name");
        assert!(dst.path().join("proj").is_dir());
        assert!(
            names_in(&dst.path().join("proj")).is_empty(),
            "the racer's folder is untouched"
        );
        assert_eq!(
            std::fs::read(dst.path().join("proj 1").join("a.txt")).unwrap(),
            b"mine"
        );
    }

    /// A folder copy whose top name is taken in the window lands under the
    /// next name and leaves the other folder as it was.
    #[test]
    fn folder_copy_never_writes_into_a_folder_that_appears_at_the_chosen_name() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        std::fs::create_dir(src.path().join("proj")).expect("mkdir source");
        std::fs::write(src.path().join("proj").join("a.txt"), b"mine").expect("write");
        paste_racing(
            dst.path(),
            src.path().join("proj"),
            FileOperation::Copy,
            |target| {
                std::fs::create_dir(target).expect("racer makes a folder");
                std::fs::write(target.join("theirs.txt"), b"theirs").expect("racer writes");
            },
        )
        .expect("copy lands under the next name");
        assert_eq!(names_in(&dst.path().join("proj")), vec!["theirs.txt"]);
        assert_eq!(
            std::fs::read(dst.path().join("proj 1").join("a.txt")).unwrap(),
            b"mine"
        );
    }

    /// When every candidate name is taken in turn, the paste stops after the
    /// bound, says so, and has overwritten nothing.
    #[test]
    fn paste_gives_up_after_every_name_is_taken_and_overwrites_nothing() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        std::fs::write(src.path().join("doc.txt"), b"mine").expect("write source");
        let mut app = FileBrowserView::new(dst.path().to_path_buf());
        app.operation_clipboard = Some(FileOperationClipboard {
            operation: FileOperation::Copy,
            paths: vec![src.path().join("doc.txt")],
        });
        let err = app
            .paste_into_current_dir_with(&mut |target: &Path| {
                std::fs::write(target, b"theirs").expect("racer writes");
            })
            .expect_err("every name was taken");
        assert!(err.contains("nothing was overwritten"), "{err}");
        let taken = names_in(dst.path());
        assert_eq!(taken.len(), PASTE_NAME_ATTEMPTS);
        for name in taken {
            assert_eq!(
                std::fs::read(dst.path().join(&name)).unwrap(),
                b"theirs",
                "{name}"
            );
        }
    }

    /// The new file has the source's mode from the moment it exists, so a
    /// private file is never readable by others while it copies.
    #[cfg(unix)]
    #[test]
    fn exclusive_copy_creates_the_file_with_the_source_mode() {
        use std::os::unix::fs::PermissionsExt;
        fn check_mode_then_copy(
            input: &mut fs::File,
            output: &mut fs::File,
        ) -> std::io::Result<()> {
            let mode = output.metadata()?.permissions().mode() & 0o777;
            if mode != 0o600 {
                return Err(std::io::Error::other(format!("created with mode {mode:o}")));
            }
            FileBrowserView::copy_file_contents(input, output)
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("secret.txt");
        std::fs::write(&source, b"private").expect("write");
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
        let target = dir.path().join("copy.txt");
        FileBrowserView::copy_file_to_new_path(&source, &target, check_mode_then_copy)
            .expect("copy with the mode checked at create");
        assert_eq!(std::fs::read(&target).unwrap(), b"private");
    }

    /// Like `fs::copy`, a source that is not a regular file is refused before
    /// anything is created.
    #[cfg(unix)]
    #[test]
    fn copy_refuses_a_source_that_is_not_a_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("copy");
        let mut created = false;
        let err = FileBrowserView::copy_file_new(Path::new("/dev/null"), &target, &mut created)
            .err()
            .expect("a device is not a regular file");
        assert!(
            err.message.contains("not a regular file"),
            "{}",
            err.message
        );
        assert!(!created);
        assert!(!target.exists());
    }

    /// The fallback for volumes without an exclusive rename (exFAT, FAT32
    /// measured): refuses a name that is taken, renames onto a free one.
    #[test]
    fn check_then_rename_refuses_a_taken_name_and_renames_onto_a_free_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.txt"), b"mine").expect("write a");
        std::fs::write(dir.path().join("b.txt"), b"theirs").expect("write b");
        let err = rename_check_then_rename(&dir.path().join("a.txt"), &dir.path().join("b.txt"))
            .expect_err("taken");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), b"theirs");
        rename_check_then_rename(&dir.path().join("a.txt"), &dir.path().join("c.txt"))
            .expect("free name");
        assert_eq!(std::fs::read(dir.path().join("c.txt")).unwrap(), b"mine");
        assert!(!dir.path().join("a.txt").exists());
    }

    /// The exclusive copy keeps what `fs::copy` kept: the file mode.
    #[cfg(unix)]
    #[test]
    fn exclusive_copy_keeps_the_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("tool.sh");
        std::fs::write(&source, b"#!/bin/sh\n").expect("write source");
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o750)).unwrap();
        let target = dir.path().join("copy.sh");
        FileBrowserView::copy_to_new_path(&source, &target)
            .ok()
            .expect("copy");
        assert_eq!(std::fs::read(&target).unwrap(), b"#!/bin/sh\n");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    /// A single-file copy that fails after creating its target leaves no
    /// truncated file and says what it removed. The byte copy writes part of
    /// the file, then fails, as a full disk or an I/O error would.
    #[test]
    fn single_file_copy_failing_mid_write_removes_its_partial_file() {
        fn half_then_fail(_: &mut fs::File, output: &mut fs::File) -> std::io::Result<()> {
            use std::io::Write;
            output.write_all(b"half")?;
            Err(std::io::Error::other("disk full"))
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.txt");
        std::fs::write(&source, b"the whole file").expect("write source");
        let target = dir.path().join("copy.txt");
        let err = FileBrowserView::copy_file_to_new_path(&source, &target, half_then_fail)
            .expect_err("the byte copy fails part way");
        assert!(!target.exists(), "no partial file is left behind");
        assert!(err.contains("Removed the partial copy"), "{err}");
    }

    /// The cleanup guard: when the copy fails before creating its target
    /// (here the target already exists as a real folder), nothing is removed.
    /// Without the `created` guard in `copy_to_new_path`, this deletes the
    /// existing folder and its file.
    #[test]
    fn copy_to_an_existing_target_fails_and_leaves_it_intact() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        std::fs::create_dir(&source).expect("mkdir source");
        std::fs::write(source.join("new.txt"), b"new").expect("write new");
        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).expect("mkdir existing");
        std::fs::write(existing.join("keep.txt"), b"keep").expect("write keep");

        let err = FileBrowserView::copy_to_new_path(&source, &existing)
            .expect_err("copying onto an existing folder must fail");

        // The name is taken: nothing was written, so nothing is removed and
        // the paste moves on to the next free name (stint 1496).
        assert!(matches!(err, PasteStepError::NameTaken));
        assert_eq!(
            names_in(&existing),
            vec!["keep.txt"],
            "existing folder intact"
        );
        assert_eq!(
            std::fs::read(existing.join("keep.txt")).expect("read keep"),
            b"keep"
        );
    }

    /// A multi-item paste that fails on a later item keeps what it already
    /// pasted and names it in the error.
    #[cfg(unix)]
    #[test]
    fn failed_multi_item_paste_names_what_it_already_pasted() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        std::fs::write(src.path().join("one.txt"), b"1").expect("write one");
        std::fs::write(src.path().join("two.txt"), b"2").expect("write two");
        let _lock = Unreadable::new(src.path().join("two.txt"));

        let mut app = FileBrowserView::new(dst.path().to_path_buf());
        app.operation_clipboard = Some(FileOperationClipboard {
            operation: FileOperation::Copy,
            paths: vec![src.path().join("one.txt"), src.path().join("two.txt")],
        });
        let err = app
            .paste_into_current_dir()
            .expect_err("second copy must fail");

        assert_eq!(names_in(dst.path()), vec!["one.txt"], "first paste kept");
        assert!(err.contains("Already pasted: one.txt"), "{err}");
    }

    /// A cut that fails partway leaves the clipboard holding only the sources
    /// that did not move, so a retry does not hit paths that already moved.
    #[cfg(unix)]
    #[test]
    fn failed_cut_keeps_only_the_unmoved_sources_on_the_clipboard() {
        use std::os::unix::fs::PermissionsExt;
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        let locked = src.path().join("locked");
        std::fs::create_dir(&locked).expect("mkdir locked");
        let one = src.path().join("one.txt");
        let two = locked.join("two.txt");
        let three = src.path().join("three.txt");
        for path in [&one, &two, &three] {
            std::fs::write(path, b"x").expect("write");
        }
        // `two`'s folder is not writable, so moving `two` out of it fails.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555))
            .expect("chmod 555");

        let mut app = FileBrowserView::new(dst.path().to_path_buf());
        app.operation_clipboard = Some(FileOperationClipboard {
            operation: FileOperation::Cut,
            paths: vec![one.clone(), two.clone(), three.clone()],
        });
        let result = app.paste_into_current_dir();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        let err = result.expect_err("move of two must fail");

        assert_eq!(names_in(dst.path()), vec!["one.txt"], "one moved");
        assert!(err.contains("Already pasted: one.txt"), "{err}");
        assert!(two.exists() && three.exists(), "unmoved sources stay put");
        let clipboard = app.operation_clipboard.as_ref().expect("clipboard kept");
        assert_eq!(clipboard.operation, FileOperation::Cut);
        assert_eq!(clipboard.paths, vec![two, three], "moved source dropped");
    }

    /// A symlink inside a copied folder is copied as a link, so a link that
    /// points back at its own folder cannot make the copy recurse.
    #[cfg(unix)]
    #[test]
    fn copying_a_folder_copies_a_symlink_cycle_as_a_link() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).expect("mkdir folder");
        std::fs::write(folder.join("keep.txt"), b"k").expect("write keep");
        std::os::unix::fs::symlink(&folder, folder.join("loop")).expect("symlink loop");

        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        app.operation_clipboard = Some(FileOperationClipboard {
            operation: FileOperation::Copy,
            paths: vec![folder.clone()],
        });

        let created = app.paste_into_current_dir().expect("paste");

        assert_eq!(created, vec![dir.path().join("folder 1")]);
        let copied_link = dir.path().join("folder 1").join("loop");
        let meta = std::fs::symlink_metadata(&copied_link).expect("copied link");
        assert!(meta.file_type().is_symlink(), "loop must stay a symlink");
        assert_eq!(std::fs::read_link(&copied_link).expect("read link"), folder);
        assert!(dir.path().join("folder 1").join("keep.txt").is_file());
    }

    #[test]
    fn f2_opens_rename_modal() {
        let (mut app, dir) = make_three_file_plugin();
        let consumed_f2 = run_handle_key(&mut app, vec![key_event(Key::F2, Modifiers::default())]);
        assert!(consumed_f2);
        assert_eq!(app.rename_path, Some(dir.path().join("alpha.txt")));
    }

    #[test]
    fn cmd_shift_c_copies_selected_path() {
        let (mut app, dir) = make_three_file_plugin();
        let expected = dir.path().join("alpha.txt").display().to_string();

        let consumed_cmd_shift_c = run_handle_key(
            &mut app,
            vec![key_event(
                Key::C,
                Modifiers {
                    command: true,
                    shift: true,
                    ..Default::default()
                },
            )],
        );
        assert!(consumed_cmd_shift_c);
        assert_eq!(app.pending_clipboard_text.take(), Some(expected));
    }

    #[test]
    fn breadcrumb_segments_split_ancestors_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("alpha").join("beta");
        std::fs::create_dir_all(&nested).expect("mkdir");
        let segments = FileBrowserView::breadcrumb_segments(&nested);
        assert!(segments.len() >= 3);
        assert_eq!(segments.last().unwrap().0, "beta");
        assert_eq!(segments.last().unwrap().1, nested);
        assert_eq!(segments[segments.len() - 2].0, "alpha");
        assert_eq!(segments[segments.len() - 2].1, dir.path().join("alpha"));
    }

    #[test]
    fn cmd_f_and_slash_enter_search_and_claim_pane_text_surface() {
        let (mut app, _dir) = make_three_file_plugin();
        let consumed = run_handle_key(
            &mut app,
            vec![key_event(
                Key::F,
                Modifiers {
                    command: true,
                    ..Default::default()
                },
            )],
        );
        assert!(consumed, "Cmd+F must enter search mode");
        assert!(app.in_search);
        assert!(app.search_focus_pending);
        assert!(app.submit_on_focused_text_input_enter());

        // Render one UI pass with a bound pane_id and verify SurfaceKey::Pane(pane_id) is registered
        // as default and claimed in the frame's SurfaceRegistry.
        let ctx = egui::Context::default();
        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        let _ = ctx.run_ui(RawInput::default(), |ui| {
            app.draw_search_bar(ui, &colors, 42);
        });
        let registry = crate::ui::focus::drain_text_surfaces(&ctx);
        let key = crate::ui::focus::SurfaceKey::Pane(42);
        assert!(
            registry.default_for(key).is_some() && registry.claim_for(key).is_some(),
            "SearchBar must register its TextInput under SurfaceKey::Pane(pane_id) and claim focus"
        );
    }

    /// Cmd+/- changes the pane `font_size`; the action palette's typed query
    /// and its command rows must scale with it (stint 1110 PR 1).
    #[test]
    fn action_palette_query_and_rows_follow_pane_font_size() {
        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        let text_sizes = |font_size: f32| {
            let (mut app, _dir) = make_three_file_plugin();
            app.font_size = font_size;
            app.open_palette("/hid");
            let title = app
                .rank_palette_candidates()
                .first()
                .expect("a candidate for /hid")
                .title
                .clone();
            let ctx = egui::Context::default();
            crate::ui::theme::setup_fonts(&ctx);
            let mut output = None;
            for frame in 0..2 {
                output = Some(ctx.run_ui(
                    RawInput {
                        time: Some(frame as f64),
                        ..Default::default()
                    },
                    |ui| {
                        app.draw_action_palette(ui, &colors, 42);
                    },
                ));
            }
            let shapes = output.unwrap().shapes;
            let size_of = |text: &str| {
                shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.job.text == text => {
                            Some(t.galley.job.sections[0].format.font_id.size)
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("no painted text {text:?}"))
            };
            (size_of("/hid"), size_of(&title))
        };
        let (query_default, row_default) = text_sizes(FONT_SIZE_DEFAULT);
        let (query_large, row_large) = text_sizes(FONT_SIZE_DEFAULT * 2.0);
        assert_eq!(query_default, FONT_SIZE_DEFAULT);
        assert_eq!(query_large, FONT_SIZE_DEFAULT * 2.0);
        assert_eq!(row_default, style::TEXT_META);
        assert_eq!(row_large, style::TEXT_META * 2.0);
    }

    #[test]
    fn search_mode_supports_paste_and_backspace_without_parent_navigation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("child");
        std::fs::create_dir_all(&sub).expect("mkdir child");
        std::fs::write(sub.join("alpha.txt"), b"hello").expect("write alpha");
        std::fs::write(dir.path().join("parent_file.txt"), b"parent").expect("write parent");

        let mut app = FileBrowserView::new(sub.clone());
        // Seed file operation clipboard to verify Cmd+V / Paste in search mode does NOT paste files.
        app.operation_clipboard = Some(FileOperationClipboard {
            operation: FileOperation::Copy,
            paths: vec![dir.path().join("parent_file.txt")],
        });

        run_handle_key(
            &mut app,
            vec![key_event(
                Key::F,
                Modifiers {
                    command: true,
                    ..Default::default()
                },
            )],
        );
        assert!(app.in_search);

        let pasted = run_handle_key(&mut app, vec![Event::Paste("alp".to_string())]);
        assert!(
            pasted,
            "Event::Paste in search mode must append to search_query"
        );
        assert_eq!(app.search_query, "alp");
        assert!(
            !sub.join("parent_file.txt").exists(),
            "pasting into search query must not trigger file paste_into_current_dir"
        );

        // Backspace while search_query is non-empty deletes the trailing character and stays in sub.
        let backspaced = run_handle_key(
            &mut app,
            vec![key_event(Key::Backspace, Modifiers::default())],
        );
        assert!(backspaced);
        assert_eq!(app.search_query, "al");
        assert_eq!(
            app.cwd, sub,
            "Backspace in search mode must not navigate to parent directory"
        );

        // Even when search_query is emptied, Backspace in search mode must not navigate to parent.
        app.search_query.clear();
        app.refilter();
        let backspaced_empty = run_handle_key(
            &mut app,
            vec![key_event(Key::Backspace, Modifiers::default())],
        );
        assert!(backspaced_empty);
        assert_eq!(
            app.cwd, sub,
            "Backspace on empty search query must stay in search mode and never navigate up"
        );
    }

    #[test]
    fn deep_search_discovers_subdirectory_paths_and_file_contents_and_activates_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested_dir = dir.path().join("sub").join("nested_target");
        std::fs::create_dir_all(&nested_dir).expect("mkdir nested");
        let nested_file = nested_dir.join("deep_widget.rs");
        std::fs::write(&nested_file, b"pub struct DeepWidget;\n").expect("write nested_file");
        let docs_dir = dir.path().join("docs");
        std::fs::create_dir_all(&docs_dir).expect("mkdir docs");
        let content_file = docs_dir.join("architecture.md");
        std::fs::write(
            &content_file,
            b"# Architecture\nUniqueNeedleToken lives inside this markdown body.\n",
        )
        .expect("write content_file");

        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());

        // 1. Enter search and query a nested directory ("nested_target").
        app.in_search = true;
        app.search_query = "nested_target".to_string();
        app.refilter();

        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline {
            let _ = app.service_external(&wake);
            if app
                .search_session
                .hits()
                .iter()
                .any(|h| h.path == nested_dir)
                && !app.search_session.is_scanning()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let dir_idx = app
            .search_session
            .hits()
            .iter()
            .position(|h| h.path == nested_dir && h.is_dir)
            .expect("deep search must find nested_target directory");
        app.selected = dir_idx;

        // Pressing Enter on a directory search hit navigates cwd into that directory and exits search.
        let entered_dir =
            run_handle_key(&mut app, vec![key_event(Key::Enter, Modifiers::default())]);
        assert!(entered_dir);
        assert!(
            !app.in_search,
            "activating directory result must exit search mode"
        );
        assert_eq!(
            app.cwd, nested_dir,
            "activating directory result must navigate cwd into that directory"
        );

        // Navigate back to root and test deep content search ("UniqueNeedleToken").
        app.navigate_into(dir.path().to_path_buf());
        app.in_search = true;
        app.search_query = "UniqueNeedleToken".to_string();
        app.refilter();

        let deadline2 = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while std::time::Instant::now() < deadline2 {
            let _ = app.service_external(&wake);
            if app
                .search_session
                .hits()
                .iter()
                .any(|h| h.path == content_file && h.kind.content_snippet().is_some())
                && !app.search_session.is_scanning()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let hit_idx = app
            .search_session
            .hits()
            .iter()
            .position(|h| h.path == content_file)
            .expect("deep content search must find UniqueNeedleToken inside docs/architecture.md");
        let snippet = app.search_session.hits()[hit_idx]
            .kind
            .content_snippet()
            .expect("content hit must include line snippet");
        assert_eq!(snippet.line_number, 2);
        assert!(snippet.line_preview.contains("UniqueNeedleToken"));

        app.selected = hit_idx;
        let entered_file =
            run_handle_key(&mut app, vec![key_event(Key::Enter, Modifiers::default())]);
        assert!(entered_file);
        assert!(app.in_search, "search stays active until the guard check");
        assert_eq!(app.opened_files.last(), Some(&content_file));
    }

    #[test]
    fn status_bar_hints_align_on_item_count_baseline_at_wide_and_narrow_widths() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("alpha.rs"), b"fn main() {}\n").expect("write alpha.rs");
        std::fs::write(dir.path().join("beta.toml"), b"[package]\n").expect("write beta.toml");

        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);

        for (w, h) in [(1100.0_f32, 720.0_f32), (640.0_f32, 520.0_f32)] {
            let mut app = FileBrowserView::new(dir.path().to_path_buf());
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(w, h),
                )),
                ..Default::default()
            };
            let _ = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show_inside(ui, |ui| {
                    let render_ctx = ViewRenderContext {
                        colors: &colors,
                        pane_id: 1,
                        synthetic_input: false,
                    };
                    app.ui(ui, &render_ctx);
                });
            });

            let layout = app
                .last_status_bar_layout
                .as_ref()
                .expect("status bar layout recorded");
            assert!(
                !layout.chip_rects.is_empty() && !layout.label_rects.is_empty(),
                "status bar must render key chips and labels at {w}x{h}"
            );
            for label_rect in &layout.label_rects {
                assert!(
                    (label_rect.center().y - layout.item_count_rect.center().y).abs() <= 0.5,
                    "hint label center y ({}) must align with item count center y ({}) at {w}x{h}",
                    label_rect.center().y,
                    layout.item_count_rect.center().y,
                );
                assert!(
                    (label_rect.max.y - layout.item_count_rect.max.y).abs() <= 0.5,
                    "hint label baseline ({}) must align with item count baseline ({}) at {w}x{h}",
                    label_rect.max.y,
                    layout.item_count_rect.max.y,
                );
            }
            for chip_rect in &layout.chip_rects {
                assert!(
                    (chip_rect.center().y - layout.item_count_rect.center().y).abs() <= 0.5,
                    "key chip center y ({}) must align with item count center y ({}) at {w}x{h}",
                    chip_rect.center().y,
                    layout.item_count_rect.center().y,
                );
            }
            let first_chip = layout.chip_rects.first().unwrap();
            let last_label = layout.label_rects.last().unwrap();
            assert!(
                first_chip.min.x >= layout.item_count_rect.max.x + style::SPACE_MD,
                "first hint chip ({}) must not collide with item count label ({}) at {w}x{h}",
                first_chip.min.x,
                layout.item_count_rect.max.x,
            );
            assert!(
                (layout.row_rect.max.x - last_label.max.x).abs() <= 2.0,
                "rightmost hint label ({}) must sit flush with status bar right edge ({}) at {w}x{h}",
                last_label.max.x,
                layout.row_rect.max.x,
            );
        }
    }

    #[test]
    fn parse_file_explorer_intent_resolves_slash_and_natural_language_phrases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main_rs = dir.path().join("main.rs");
        let docs_dir = dir.path().join("docs");
        std::fs::write(&main_rs, b"fn main() {}\n").expect("write main.rs");
        std::fs::create_dir(&docs_dir).expect("mkdir docs");

        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        // Select main.rs explicitly for selection-contextual phrases like "rename to main_v2.rs".
        let main_idx = app
            .entries
            .iter()
            .position(|e| e.path == main_rs)
            .expect("main.rs entry");
        app.selected = main_idx;

        let selected_paths = app.selected_paths();
        let ctx = app.intent_context(&selected_paths);

        assert_eq!(
            parse_file_explorer_intent("/hidden", &ctx),
            Some(FileExplorerIntent::ToggleHidden { enabled: None })
        );
        assert_eq!(
            parse_file_explorer_intent("/new file notes.md", &ctx),
            Some(FileExplorerIntent::CreateFile {
                name: "notes.md".to_string(),
                open_in_editor: true,
            })
        );
        assert_eq!(
            parse_file_explorer_intent("/new folder specs", &ctx),
            Some(FileExplorerIntent::CreateFolder {
                name: "specs".to_string(),
            })
        );
        assert_eq!(
            parse_file_explorer_intent("rename to main_v2.rs", &ctx),
            Some(FileExplorerIntent::Rename {
                target: main_rs.clone(),
                new_name: "main_v2.rs".to_string(),
            })
        );
        assert_eq!(
            parse_file_explorer_intent("/sort size asc", &ctx),
            Some(FileExplorerIntent::SortBy {
                column: ColumnId::Size,
                direction: SortDirection::Asc,
            })
        );
        assert_eq!(
            parse_file_explorer_intent("show hidden files", &ctx),
            Some(FileExplorerIntent::ToggleHidden {
                enabled: Some(true),
            })
        );

        // Verify additional variants and serde round-trip on FileExplorerIntent.
        assert_eq!(
            parse_file_explorer_intent("/trash", &ctx),
            Some(FileExplorerIntent::MoveToTrash {
                targets: vec![main_rs.clone()],
            })
        );
        assert_eq!(
            parse_file_explorer_intent("/open", &ctx),
            Some(FileExplorerIntent::OpenInEditor {
                path: main_rs.clone(),
            })
        );
        let open_with_default = FileExplorerIntent::OpenWithDefault {
            path: main_rs.clone(),
        };
        for phrase in ["/default", "open in default app", "open with default app"] {
            assert_eq!(
                parse_file_explorer_intent(phrase, &ctx),
                Some(open_with_default.clone()),
                "{phrase}"
            );
        }
        assert_eq!(
            open_with_default.preview_chip(&ctx),
            "Open with default app: main.rs [Enter]"
        );
        assert_eq!(
            parse_file_explorer_intent("/reveal", &ctx),
            Some(FileExplorerIntent::Reveal {
                path: main_rs.clone(),
            })
        );
        assert_eq!(
            parse_file_explorer_intent("/cd", &ctx),
            Some(FileExplorerIntent::CdTerminal {
                path: dir.path().to_path_buf(),
            })
        );
        assert_eq!(
            parse_file_explorer_intent("/folders-first", &ctx),
            Some(FileExplorerIntent::ToggleFoldersFirst { enabled: None })
        );

        let intent = FileExplorerIntent::CreateFile {
            name: "hello.rs".to_string(),
            open_in_editor: true,
        };
        let encoded = serde_json::to_string(&intent).expect("serialize intent");
        let decoded: FileExplorerIntent =
            serde_json::from_str(&encoded).expect("deserialize intent");
        assert_eq!(decoded, intent);
    }

    #[test]
    fn execute_create_file_intent_creates_selects_and_queues_open_artifact() {
        let (mut app, dir) = make_three_file_plugin();
        app.take_pending_commands();

        app.execute_intent(FileExplorerIntent::CreateFile {
            name: "hello.rs".to_string(),
            open_in_editor: true,
        })
        .expect("CreateFile intent must execute cleanly");
        app.settle();

        let expected_path = dir.path().join("hello.rs");
        assert!(expected_path.is_file(), "hello.rs must be created in cwd");
        assert_eq!(
            app.selected_entry().map(|e| &e.path),
            Some(&expected_path),
            "created file must be selected in FileBrowserView"
        );
        assert_eq!(app.opened_files.last(), Some(&expected_path));

        let cmds = app.take_pending_commands();
        assert_eq!(
            cmds.len(),
            1,
            "CreateFile with open_in_editor must queue OpenArtifact"
        );
        assert!(matches!(
            &cmds[0],
            ViewCommand::OpenArtifact {
                path,
                mode: plexi_protocol::ArtifactOpenMode::OpenInPane,
                ..
            } if path == &expected_path.display().to_string()
        ));
    }

    /// Stint 1894: creating a file whose name is taken (by a file, a folder or
    /// a dangling link) says so, opens nothing and leaves the entry alone.
    #[test]
    fn create_file_with_a_taken_name_is_refused_and_opens_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("taken.txt"), b"keep").expect("write taken");
        std::fs::write(dir.path().join(".taken"), b"keep").expect("write hidden taken");
        std::fs::create_dir(dir.path().join("folder")).expect("create folder");
        std::os::unix::fs::symlink(dir.path().join("gone"), dir.path().join("link"))
            .expect("create dangling link");
        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        app.take_pending_commands();
        for name in ["taken.txt", ".taken", "folder", "link"] {
            let result = app.execute_intent(FileExplorerIntent::CreateFile {
                name: name.to_string(),
                open_in_editor: true,
            });
            let err = result.expect_err(name);
            assert!(err.contains("already exists"), "{err}");
        }
        assert!(app.opened_files.is_empty(), "nothing may open");
        assert!(app.take_pending_commands().is_empty(), "nothing may open");
        assert!(!app.columns.prefs.show_hidden, "a refusal changes no setting");
        for name in ["taken.txt", ".taken"] {
            assert_eq!(std::fs::read(dir.path().join(name)).unwrap(), b"keep");
        }
        assert!(!dir.path().join("gone").exists(), "the link target stays absent");
    }

    #[test]
    fn palette_slash_hidden_toggles_show_hidden_and_claims_text_surface() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("visible.rs"), b"fn main() {}\n").expect("write visible");
        std::fs::write(dir.path().join(".env"), b"SECRET=1\n").expect("write hidden");

        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        assert!(!app.columns.prefs.show_hidden);

        // Press `/` to open the action palette pre-filled with `/`.
        let entered = run_handle_key(&mut app, vec![key_event(Key::Slash, Modifiers::default())]);
        assert!(entered);
        assert!(app.in_palette);
        assert_eq!(app.palette_query, "/");
        assert!(app.submit_on_focused_text_input_enter());

        // Render one UI pass of the action palette and verify SurfaceKey::Pane(pane_id) is claimed.
        let ctx = egui::Context::default();
        // Kit buttons label in the medium UI family, which a bare context does not bind.
        crate::ui::theme::setup_fonts(&ctx);
        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        let _ = ctx.run_ui(RawInput::default(), |ui| {
            app.draw_action_palette(ui, &colors, 77);
        });
        let registry = crate::ui::focus::drain_text_surfaces(&ctx);
        let key = crate::ui::focus::SurfaceKey::Pane(77);
        assert!(
            registry.default_for(key).is_some() && registry.claim_for(key).is_some(),
            "Action palette must register its TextInput under SurfaceKey::Pane(pane_id) and claim focus"
        );

        // Type `hidden` (completing `/hidden`) and press Enter.
        let toggled = run_handle_key(
            &mut app,
            vec![
                Event::Text("hidden".to_string()),
                key_event(Key::Enter, Modifiers::default()),
            ],
        );
        assert!(toggled);
        assert!(
            !app.in_palette,
            "palette must close after executing /hidden"
        );
        assert!(
            app.columns.prefs.show_hidden,
            "/hidden + Enter must toggle show_hidden on"
        );
        assert!(
            app.entries.iter().any(|e| e.name == ".env"),
            "hidden file must appear in entries after /hidden executes"
        );
    }

    #[test]
    fn slash_new_folder_prompts_for_a_name_before_creating() {
        let (mut app, dir) = make_three_file_plugin();

        run_handle_key(&mut app, vec![key_event(Key::Slash, Modifiers::default())]);
        assert_eq!(app.palette_query, "/");
        run_handle_key(
            &mut app,
            vec![
                Event::Text("new folder".to_string()),
                key_event(Key::Enter, Modifiers::default()),
            ],
        );
        assert!(
            app.in_palette,
            "selecting /new folder without an argument must stay in palette for slot entry"
        );
        assert_eq!(app.palette_query, "/new folder ");
        assert!(!dir.path().join("Untitled Folder").exists());

        run_handle_key(
            &mut app,
            vec![
                Event::Text("design_docs".to_string()),
                key_event(Key::Enter, Modifiers::default()),
            ],
        );
        app.settle();
        assert!(!app.in_palette);
        assert!(dir.path().join("design_docs").is_dir());
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("design_docs")
        );
    }

    #[test]
    fn bare_slash_palette_query_shows_neutral_command_mode_hint_chip() {
        let (mut app, _dir) = make_three_file_plugin();
        run_handle_key(&mut app, vec![key_event(Key::Slash, Modifiers::default())]);
        assert!(app.in_palette);
        assert_eq!(app.palette_query, "/");
        assert_eq!(app.palette_selected, 0);

        let candidates = app.rank_palette_candidates();
        let (badge_label, chip_text, is_ready) = app
            .palette_preview_chip(&candidates)
            .expect("palette preview chip");
        assert_eq!(badge_label, "CMD");
        assert!(
            chip_text.contains("Type a command"),
            "bare `/` at index 0 must show neutral command-mode hint instead of SLOT prompt, got: {chip_text}"
        );
        assert!(!is_ready);

        // Moving down with ↓ switches the preview chip to the selected candidate's SLOT/INTENT preview.
        run_handle_key(
            &mut app,
            vec![key_event(Key::ArrowDown, Modifiers::default())],
        );
        assert_eq!(app.palette_selected, 1);
        let (moved_badge, _moved_text, _moved_ready) = app
            .palette_preview_chip(&candidates)
            .expect("palette preview chip after arrow down");
        assert!(matches!(moved_badge, "INTENT" | "SLOT"));
    }

    #[test]
    fn sort_candidates_have_concrete_slash_syntax_and_human_readable_subtitles() {
        let (_plugin, dir) = make_three_file_plugin();
        let ctx = intent::FileExplorerContext::new(dir.path(), None, &[], &[], false, true);
        let candidates = intent::rank_file_explorer_candidates("/sort", &ctx);
        assert!(!candidates.is_empty());

        let size_desc = candidates
            .iter()
            .find(|c| c.slash_syntax == "/sort size desc")
            .expect("expected `/sort size desc` candidate");
        assert_eq!(size_desc.subtitle, "Largest files first");
        assert_ne!(size_desc.subtitle, size_desc.slash_syntax);

        for candidate in candidates
            .iter()
            .filter(|c| c.slash_syntax.starts_with("/sort"))
        {
            assert_ne!(
                candidate.slash_syntax, "/sort <column> [asc|desc]",
                "sort candidate must have concrete slash_syntax, not template placeholder"
            );
            assert_ne!(
                candidate.subtitle, candidate.slash_syntax,
                "sort candidate subtitle must be human-readable, not identical to slash_syntax"
            );
        }
    }

    #[test]
    fn host_harness_file_browser_palette_executes_hidden_and_create_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("existing.rs"), b"pub fn existing() {}\n")
            .expect("write existing.rs");
        std::fs::write(dir.path().join(".secret"), b"hidden\n").expect("write .secret");

        let mut h = crate::testing::HostHarness::new();
        h.app.open_builtin_view_pane(
            Box::new(FileBrowserView::new(dir.path().to_path_buf())),
            crate::app::permissions::PluginPermissions::builtin(),
            dir.path().to_path_buf(),
            None,
            None,
            None,
        );
        h.run_frames(2);

        let tap_key = |h: &mut crate::testing::HostHarness, key: Key, modifiers: Modifiers| {
            h.frame(RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                modifiers,
                events: vec![
                    egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    },
                    egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: false,
                        repeat: false,
                        modifiers,
                    },
                ],
                ..Default::default()
            });
        };

        // 1. Press `/` in the File Explorer pane, type `hidden`, and press Enter.
        tap_key(&mut h, Key::Slash, Modifiers::NONE);
        h.frame(RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: vec![egui::Event::Text("hidden".to_string())],
            ..Default::default()
        });
        tap_key(&mut h, Key::Enter, Modifiers::NONE);
        h.run_frames(1);

        let show_hidden = h.app.windows[0]
            .panes
            .values_mut()
            .find_map(|p| {
                let crate::host::pane::ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime
                else {
                    return None;
                };
                b.as_any_mut().downcast_ref::<FileBrowserView>()
            })
            .map(|fb| fb.columns.prefs.show_hidden)
            .expect("file_browser runtime");
        assert!(
            show_hidden,
            "HostHarness `/` -> `hidden` -> `Enter` must toggle show_hidden"
        );

        // 2. Press `/` again, type `new file hello.rs`, and press Enter: creates hello.rs, selects it, and opens in editor.
        tap_key(&mut h, Key::Slash, Modifiers::NONE);
        h.frame(RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: vec![egui::Event::Text("new file hello.rs".to_string())],
            ..Default::default()
        });
        tap_key(&mut h, Key::Enter, Modifiers::NONE);
        h.run_frames(2);
        h.app.wait_for_file_opens_for_test();

        let hello_path = dir.path().join("hello.rs");
        assert!(hello_path.is_file(), "hello.rs must exist on disk");
        assert!(
            h.pane_count() >= 2,
            "CreateFile with open_in_editor must open hello.rs in a sibling editor pane"
        );
    }

    #[test]
    fn host_harness_file_browser_overlay_keeps_new_pane_and_new_file_separate() {
        let mut h = crate::testing::HostHarness::new();
        let root = h.workspace_root();
        let underlying = h.add_test_pane();
        h.focus_pane(underlying).run_frames(2);
        h.app.open_builtin_view_pane(
            Box::new(FileBrowserView::new(root.clone())),
            crate::app::permissions::PluginPermissions::builtin(),
            root.clone(),
            None,
            Some("overlay"),
            None,
        );
        h.run_frames(2);
        let original_window = h.app.active_window;
        let explorer = h.app.active_focused_pane_id().expect("focused overlay");
        let view = h.app.windows[original_window].panes[&explorer]
            .as_view()
            .expect("focused pane is a view");
        assert_eq!(view.runtime.type_id(), "file_browser");
        assert!(view.overlay_replaced.is_some());
        let window_count = h.window_count();

        h.press_key(Key::N, Modifiers::COMMAND).run_frames(2);

        assert_eq!(h.window_count(), window_count + 1);
        assert_ne!(h.app.active_window, original_window);
        let terminal = h.app.active_focused_pane_id().expect("new pane");
        assert!(h.app.windows[h.app.active_window].panes[&terminal]
            .as_terminal()
            .is_some());

        h.frame(RawInput {
            events: vec![Event::Key {
                key: Key::N,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        });
        assert!(h.app.pane_navigate(explorer));
        h.run_frames(2);
        assert_eq!(h.app.active_focused_pane_id(), Some(explorer));
        let context_count = h.app.router.len();
        let original_context = h.app.router.active().context_id;
        let new_context_modifiers = Modifiers::COMMAND | Modifiers::SHIFT;

        h.press_key(Key::N, new_context_modifiers).run_frames(2);

        let (_, browser) = explorer_in_harness(&mut h);
        assert!(
            !browser.in_palette,
            "Cmd+Shift+N must leave Explorer Actions closed"
        );
        assert_eq!(h.app.router.len(), context_count + 1);
        assert_ne!(h.app.router.active().context_id, original_context);
        // Host dispatch can hide a duplicate binding from the focused view.
        assert_eq!(
            classify_events(
                vec![key_event(Key::N, new_context_modifiers)],
                new_context_modifiers,
                false,
            ),
            None,
            "Cmd+Shift+N must have no Explorer binding"
        );

        assert!(h.app.pane_navigate(explorer));
        h.run_frames(2);
        h.press_key(Key::Slash, Modifiers::NONE);
        type_frame(&mut h, "new file t.md");
        h.press_key(Key::Enter, Modifiers::NONE);

        assert!(root.join("t.md").is_file(), "Explorer must create t.md");
    }

    /// A File Explorer pane in a real host, settled until it owns input.
    fn explorer_harness(dir: &Path) -> crate::testing::HostHarness {
        let mut h = crate::testing::HostHarness::new();
        h.app.open_builtin_view_pane(
            Box::new(FileBrowserView::new(dir.to_path_buf())),
            crate::app::permissions::PluginPermissions::builtin(),
            dir.to_path_buf(),
            None,
            None,
            None,
        );
        h.run_frames(2);
        h
    }

    fn explorer_in_harness(h: &mut crate::testing::HostHarness) -> (u64, &mut FileBrowserView) {
        h.app
            .windows
            .iter_mut()
            .flat_map(|w| w.panes.iter_mut())
            .find_map(|(pane_id, pane)| {
                let crate::host::pane::ViewRuntime::Builtin(b) = &mut pane.as_view_mut()?.runtime
                else {
                    return None;
                };
                let browser = b.as_any_mut().downcast_mut::<FileBrowserView>()?;
                Some((*pane_id, browser))
            })
            .expect("file_browser runtime")
    }

    #[test]
    fn search_enter_refusal_keeps_query_row_and_folder_and_hides_paths() {
        let mut h = crate::testing::HostHarness::new();
        let context_root = h.workspace_root().canonicalize().unwrap();
        let launch_dir = context_root.join("launch-dir");
        fs::create_dir(&launch_dir).unwrap();
        for name in ["match-a.md", "match-b.md"] {
            fs::write(context_root.join(name), "outside the launch folder").unwrap();
        }
        h.app.set_context_root(context_root.clone(), None);
        h.app.open_builtin_view_pane(
            Box::new(FileBrowserView::new(launch_dir.clone())),
            crate::app::permissions::PluginPermissions::builtin(),
            launch_dir.clone(),
            None,
            None,
            None,
        );
        h.run_frames(2);
        h.press_key(Key::ArrowLeft, Modifiers::NONE);
        type_frame(&mut h, "match-");
        let (pane, browser) = explorer_in_harness(&mut h);
        assert_eq!(browser.cwd, context_root);
        assert_eq!(browser.search_query, "match-");
        assert_eq!(browser.search_session.hits().len(), 2);
        h.press_key(Key::ArrowDown, Modifiers::NONE);
        let (_, browser) = explorer_in_harness(&mut h);
        let row = browser.selected;
        assert_eq!(row, 1);
        let selected = browser.selected_search_hit().unwrap().path.clone();
        let before = h.pane_count();

        h.inject_ipc(plexi_protocol::HostRequest::KeyPane {
            pane_id: pane,
            key: "enter".into(),
            response_file: None,
        });
        h.run_frames(3);
        h.app.wait_for_file_opens_for_test();
        h.run_frames(1);

        assert_eq!(h.pane_count(), before);
        let (_, browser) = explorer_in_harness(&mut h);
        assert!(browser.in_search, "refusal must leave search active");
        assert_eq!(browser.search_query, "match-");
        assert_eq!(browser.cwd, context_root);
        assert_eq!(browser.selected, row);
        assert_eq!(browser.selected_search_hit().unwrap().path, selected);
        assert_painted_open_refusal(&h, [&selected, &launch_dir]);
    }

    #[test]
    fn explorer_symlink_refusal_hides_resolved_path_and_launch_root() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let folder = parent.join("launch-dir");
        let resolved = parent.join("private-destination.md");
        fs::create_dir(&folder).unwrap();
        fs::write(&resolved, "outside the launch folder").unwrap();
        std::os::unix::fs::symlink(&resolved, folder.join("link.md")).unwrap();
        let mut h = explorer_harness(&folder);
        let before = h.pane_count();

        h.press_key(Key::Enter, Modifiers::NONE).run_frames(2);
        h.app.wait_for_file_opens_for_test();
        h.run_frames(1);

        assert_eq!(h.pane_count(), before);
        assert_painted_open_refusal(&h, [&resolved, &folder]);
    }

    fn assert_painted_open_refusal(h: &crate::testing::HostHarness, paths: [&Path; 2]) {
        let output = h.last_full_output.as_ref().unwrap();
        let reason = "The selected file is outside this folder";
        let mut painted_reason = false;
        for shape in &output.shapes {
            if let egui::Shape::Text(text) = &shape.shape {
                let label = text.galley.text();
                painted_reason |= label == reason;
                for path in paths {
                    assert!(!label.contains(path.to_str().unwrap()), "{label}");
                }
            }
        }
        assert!(painted_reason, "Explorer should paint the generic refusal");
    }

    #[test]
    fn search_enter_opens_in_folder_and_exits_search() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let path = folder.join("inside.md");
        fs::write(&path, "inside the launch folder").unwrap();
        let mut h = explorer_harness(&folder);
        type_frame(&mut h, "inside");
        assert_eq!(
            explorer_in_harness(&mut h).1.selected_search_hit().unwrap().path,
            path
        );

        h.press_key(Key::Enter, Modifiers::NONE).run_frames(2);
        h.app.wait_for_file_opens_for_test();
        h.run_frames(1);

        let editor = h.app.windows[0]
            .panes
            .iter()
            .find_map(|(id, pane)| {
                (pane.as_view()?.runtime.type_id() == "text-editor").then_some(*id)
            })
            .expect("Enter should open the selected file");
        let buffer = h.text_editor_mut(editor).open_buffer();
        assert_eq!(Path::new(&buffer.path), path);
        assert_eq!(buffer.text, "inside the launch folder");
        assert!(!explorer_in_harness(&mut h).1.in_search);
    }

    /// The egui id `draw_search_bar` gives the search TextEdit.
    fn explorer_search_input_id(pane_id: u64) -> egui::Id {
        egui::Id::new(("file_browser_search", pane_id))
    }

    /// One frame carrying exactly the text events a keystroke produces.
    fn type_frame(h: &mut crate::testing::HostHarness, text: &str) {
        h.frame(RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: vec![egui::Event::Text(text.to_string())],
            ..Default::default()
        });
    }

    /// Leave a caret at `index` in the search field's stored TextEdit state,
    /// the state a prior focus of the field leaves behind.
    fn store_search_caret(h: &mut crate::testing::HostHarness, index: usize) {
        let (pane_id, _) = explorer_in_harness(h);
        let id = explorer_search_input_id(pane_id);
        let mut state = egui::TextEdit::load_state(&h.app.ctx, id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(index),
            )));
        state.store(&h.app.ctx, id);
    }

    fn search_query_and_caret(h: &mut crate::testing::HostHarness) -> (String, Option<usize>) {
        let (pane_id, browser) = explorer_in_harness(h);
        let query = browser.search_query.clone();
        let caret = egui::TextEdit::load_state(&h.app.ctx, explorer_search_input_id(pane_id))
            .and_then(|state| state.cursor.char_range())
            .map(|range| range.primary.index);
        (query, caret)
    }

    /// One frame carrying what a physical letter key produces: the key press
    /// and its text.
    fn press_letter_frame(h: &mut crate::testing::HostHarness, key: Key) {
        let text = key.name().to_lowercase();
        h.frame(RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: vec![key_event(key, Modifiers::NONE), Event::Text(text)],
            ..Default::default()
        });
    }

    /// Walkthrough step 3 (stint 1904): a name typed into an Explorer filters.
    #[test]
    fn typing_rea_filters_and_opens_no_dialog() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["README.md", "other.txt"] {
            std::fs::write(dir.path().join(name), b"x").expect("write fixture");
        }
        let mut h = explorer_harness(dir.path());
        for key in [Key::R, Key::E, Key::A] {
            press_letter_frame(&mut h, key);
        }
        h.run_frames(1);
        let (_, browser) = explorer_in_harness(&mut h);
        assert_eq!(browser.search_query, "rea");
        assert!(!browser.dialog_open(), "typing a name must open no dialog");
        assert_eq!(selected_hit_name(browser).as_deref(), Some("README.md"));
    }

    /// Ian, 2026-11-25: j and k move the selection. They do so only while no
    /// text is being edited; a filter that has text takes them.
    #[test]
    fn j_and_k_move_while_the_filter_is_empty_and_type_once_it_has_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["a.txt", "b.txt"] {
            std::fs::write(dir.path().join(name), b"x").expect("write fixture");
        }
        let mut h = explorer_harness(dir.path());
        press_letter_frame(&mut h, Key::J);
        assert_eq!(explorer_in_harness(&mut h).1.selected, 1);
        press_letter_frame(&mut h, Key::K);
        let (_, browser) = explorer_in_harness(&mut h);
        assert_eq!(browser.selected, 0);
        assert!(!browser.in_search, "j and k leave the filter empty");

        for key in [Key::A, Key::J, Key::K] {
            press_letter_frame(&mut h, key);
        }
        h.run_frames(1);
        assert_eq!(explorer_in_harness(&mut h).1.search_query, "ajk");
    }

    /// Walkthrough step 3 presses the hidden-files chord with `rea` typed.
    #[test]
    fn hidden_files_chord_works_while_filtering_and_keeps_the_query() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(".real"), b"x").expect("write fixture");
        let mut h = explorer_harness(dir.path());
        for key in [Key::R, Key::E, Key::A] {
            press_letter_frame(&mut h, key);
        }
        assert_eq!(explorer_in_harness(&mut h).1.search_session.hits().len(), 0);
        h.press_key(Key::Period, Modifiers::COMMAND | Modifiers::SHIFT);
        h.run_frames(1);
        let (_, browser) = explorer_in_harness(&mut h);
        assert!(browser.show_hidden());
        assert_eq!(browser.search_query, "rea");
        assert_eq!(selected_hit_name(browser).as_deref(), Some(".real"));
    }

    /// Every open Explorer's folder, whether it lists `.hidden`, and its
    /// selected file.
    fn open_explorers(h: &mut crate::testing::HostHarness) -> Vec<(PathBuf, bool, Option<String>)> {
        let mut found: Vec<_> = h
            .app
            .windows
            .iter_mut()
            .flat_map(|w| w.panes.values_mut())
            .filter_map(|pane| {
                let crate::host::pane::ViewRuntime::Builtin(b) = &mut pane.as_view_mut()?.runtime
                else {
                    return None;
                };
                let browser = b.as_any_mut().downcast_mut::<FileBrowserView>()?;
                Some((
                    browser.cwd.clone(),
                    browser.entries.iter().any(|e| e.name == ".hidden"),
                    browser.selected_entry().map(|e| e.name.clone()),
                ))
            })
            .collect();
        found.sort();
        found
    }

    /// Walkthrough step 3 (stint 1904): one hidden-files choice for every
    /// Explorer, open or new, in any folder, and after a restart.
    #[test]
    fn hidden_files_choice_reaches_a_new_explorer_and_survives_restart() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = |name: &str| root.path().join(name);
        for name in ["a", "b", "c", "d"] {
            std::fs::create_dir(dir(name)).expect("mkdir");
            for file in [".hidden", "seen.txt"] {
                std::fs::write(dir(name).join(file), b"x").expect("write fixture");
            }
        }
        let seen = || Some("seen.txt".to_string());
        let mut h = crate::testing::HostHarness::new();
        let config = h.profile_dir().join("config.toml");
        std::fs::write(&config, "# mine\nfont_size = 15.0 # big\n").expect("write config");
        h.app.open_file_browser_at(dir("a"));
        h.run_frames(2);
        h.app.open_file_browser_at(dir("b"));
        h.run_frames(2);
        assert_eq!(
            open_explorers(&mut h),
            [(dir("a"), false, seen()), (dir("b"), false, seen())]
        );

        h.press_key(Key::Period, Modifiers::COMMAND | Modifiers::SHIFT);
        h.run_frames(1);
        h.app.open_file_browser_at(dir("c"));
        h.run_frames(2);
        let open = open_explorers(&mut h);
        assert!(open.iter().all(|(_, hidden, _)| *hidden), "{open:?}");
        assert_eq!(open[0].2, seen(), "a pushed choice keeps the selected file");

        h.app.flush_explorer_prefs_persist_now();
        assert_eq!(
            std::fs::read_to_string(&config).expect("read config"),
            "# mine\nfont_size = 15.0 # big\n\n[explorer]\nshow_hidden = true\n"
        );
        let mut restarted = crate::testing::HostHarness::from_profile_dir(h.profile_dir());
        restarted.app.open_file_browser_at(dir("d"));
        restarted.run_frames(2);
        let open = open_explorers(&mut restarted);
        assert_eq!(open.len(), 1);
        assert!(open[0].1, "the choice survives a restart");
    }

    /// Each preference reaches the host from the control that changes it.
    #[test]
    fn every_preference_change_is_sent_to_the_host() {
        let (mut app, _dir) = make_populated_dir_plugin();
        let sent = |app: &mut FileBrowserView| {
            app.take_pending_commands()
                .into_iter()
                .filter_map(|command| match command {
                    ViewCommand::SetExplorerPrefs(prefs) => Some(prefs),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for intent in ["/hidden", "/folders", "/sort name asc"] {
            let parsed = app.parse_intent(intent).expect(intent);
            app.execute_intent(parsed).expect(intent);
            assert_eq!(sent(&mut app), [app.columns.prefs.clone()], "{intent}");
        }
        assert_ne!(app.columns.prefs, ExplorerPrefs::default());
        assert!(app.columns.prefs.show_hidden && app.columns.prefs.folders_first);

        app.change_prefs(|prefs| prefs.set_column_visible(ColumnId::Kind, true));
        assert_eq!(sent(&mut app), [app.columns.prefs.clone()]);

        let pushed = ExplorerPrefs::default();
        app.apply_explorer_prefs(&pushed);
        assert_eq!(app.columns.prefs, pushed);
        assert!(sent(&mut app).is_empty(), "a value from the host is not sent back");

        for create in ["/new file .one", "/hidden", "/new folder .two"] {
            let parsed = app.parse_intent(create).expect(create);
            app.execute_intent(parsed).expect(create);
            assert_eq!(sent(&mut app), [app.columns.prefs.clone()], "{create}");
        }
        assert!(app.columns.prefs.show_hidden);
        let parsed = app.parse_intent("/hidden").expect("/hidden");
        app.execute_intent(parsed).expect("/hidden");
        sent(&mut app);
        let taken = app.parse_intent("/new folder .two").expect("new folder");
        app.execute_intent(taken).expect_err("the name is taken");
        assert!(sent(&mut app).is_empty(), "a refusal changes no setting");
    }

    /// A bare letter bound in browsing swallows the first letter of a name.
    #[test]
    fn only_j_and_k_are_bare_letter_bindings() {
        let letters: Vec<_> = EXPLORER_KEYS
            .iter()
            .filter(|row| !matches!(row.mods, KeyMods::Cmd { .. } | KeyMods::Ctrl))
            .filter(|row| row.mode != KeyMode::Typing)
            .map(|row| row.key)
            .filter(|key| {
                let name = key.name();
                name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic()
            })
            .collect();
        assert_eq!(letters, [Key::J, Key::K]);
    }

    #[test]
    fn explorer_search_keeps_typed_order_after_a_stale_caret_from_an_earlier_focus() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("abc.txt"), b"x").expect("write abc.txt");
        let mut h = explorer_harness(dir.path());
        // An earlier focus of the empty field left its caret at 0.
        store_search_caret(&mut h, 0);

        for ch in ["a", "b", "c"] {
            type_frame(&mut h, ch);
        }
        h.run_frames(1);

        assert_eq!(
            search_query_and_caret(&mut h),
            ("abc".to_string(), Some(3)),
            "the keystroke that opens search is consumed once and later keys append after it"
        );
    }

    #[test]
    fn explorer_search_keeps_typed_order_on_cold_open_burst_and_unicode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cases: [(&[&str], &str); 3] = [
            (&["a", "b", "c"], "abc"),
            (&["ab", "c"], "abc"),
            (&["\u{e9}", "\u{df}", "x"], "\u{e9}\u{df}x"),
        ];
        for (keys, expected) in cases {
            let mut h = explorer_harness(dir.path());
            for key in keys {
                type_frame(&mut h, key);
            }
            h.run_frames(1);
            assert_eq!(
                search_query_and_caret(&mut h),
                (expected.to_string(), Some(expected.chars().count())),
                "typing {keys:?} into a freshly opened explorer"
            );
        }
    }

    #[test]
    fn explorer_search_keeps_an_intentional_mid_query_caret() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut h = explorer_harness(dir.path());
        for ch in ["a", "b", "c"] {
            type_frame(&mut h, ch);
        }
        h.run_frames(1);
        assert_eq!(search_query_and_caret(&mut h).0, "abc");

        // The user moves the caret back inside the query; the field owns it.
        store_search_caret(&mut h, 1);
        type_frame(&mut h, "x");
        h.run_frames(1);

        assert_eq!(
            search_query_and_caret(&mut h),
            ("axbc".to_string(), Some(2)),
            "a caret the user placed mid-query must not be forced to the end"
        );
    }

    #[test]
    fn plain_text_search_discoverable_and_interactive_on_initial_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("alpha.rs"), b"fn alpha() {}\n").expect("write alpha");
        std::fs::write(dir.path().join("beta.txt"), b"beta content\n").expect("write beta");

        let mut app = FileBrowserView::new(dir.path().to_path_buf());
        assert!(
            !app.in_search,
            "initial Explorer open must start in browsing mode"
        );

        // 1. Initial UI pass renders the SearchBar affordance
        let ctx = egui::Context::default();
        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        crate::ui::theme::setup_fonts(&ctx);
        let raw = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run_ui(raw, |ui| {
            let render_ctx = ViewRenderContext {
                pane_id: 100,
                colors: &colors,
                synthetic_input: false,
            };
            app.ui(ui, &render_ctx);
        });
        assert!(
            !app.in_search,
            "rendering idle search bar must keep browsing mode"
        );

        // 2. Typing ordinary text ("alp") enters search mode, populates query, and filters entries
        let consumed_text = run_handle_key(&mut app, vec![Event::Text("alp".to_string())]);
        assert!(
            consumed_text,
            "typing ordinary text must be consumed by search entry"
        );
        assert!(app.in_search, "typing ordinary text must enter search mode");
        assert_eq!(app.search_query, "alp");
        assert!(
            app.search_focus_pending,
            "search focus must be pending on keyboard entry"
        );
        assert_eq!(
            app.search_session.hits().len(),
            1,
            "filtered hits must contain alpha.rs"
        );
        assert_eq!(
            app.search_session.hits()[0].path,
            dir.path().join("alpha.rs")
        );

        // 3. Enter queues the open and keeps the search until the guard check.
        let consumed_enter =
            run_handle_key(&mut app, vec![key_event(Key::Enter, Modifiers::default())]);
        assert!(consumed_enter);
        assert_eq!(app.opened_files.last(), Some(&dir.path().join("alpha.rs")));
        assert!(app.in_search);
        assert_eq!(app.search_query, "alp");
    }

    #[test]
    fn slash_enters_action_palette() {
        let (mut app, _dir) = make_three_file_plugin();

        let consumed_slash =
            run_handle_key(&mut app, vec![key_event(Key::Slash, Modifiers::default())]);
        assert!(consumed_slash);
        assert!(app.in_palette);
        assert_eq!(app.palette_query, "/");
        assert!(!app.in_search);
    }

    #[test]
    fn search_escape_returns_to_browsing() {
        let (mut app, _dir) = make_populated_dir_plugin();
        run_handle_key(&mut app, vec![Event::Text("file".to_string())]);
        assert!(app.in_search);
        assert_eq!(app.search_query, "file");

        let consumed_esc =
            run_handle_key(&mut app, vec![key_event(Key::Escape, Modifiers::default())]);
        assert!(consumed_esc);
        assert!(!app.in_search, "Escape must exit search mode");
        assert_eq!(app.search_query, "", "search query must be cleared on exit");
        assert!(
            !app.should_close,
            "Escape from search mode must not close the browser"
        );
    }

    #[test]
    fn empty_search_result_state_and_lifecycle_trace() {
        let logs = crate::testing::test_log::capture();

        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("file.txt"), b"content").expect("write");
        let mut app = FileBrowserView::new(dir.path().to_path_buf());

        // Enter search with query that has no matches
        run_handle_key(
            &mut app,
            vec![Event::Text("nonexistent_needle".to_string())],
        );
        assert!(app.in_search);
        assert_eq!(app.search_result_count(), 0);

        // Verify lifecycle trace was emitted and that raw query was NOT logged
        let logs_after_entry = logs.lines();
        assert!(
            logs_after_entry
                .iter()
                .any(|line| line.contains("file_browser: entering search mode")),
            "entering search mode must emit an info lifecycle trace"
        );
        assert!(
            !logs_after_entry
                .iter()
                .any(|line| line.contains("nonexistent_needle")),
            "search lifecycle traces must never log the raw query text"
        );

        // Render UI and verify empty state message is shown
        let ctx = egui::Context::default();
        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        crate::ui::theme::setup_fonts(&ctx);
        let raw = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            let render_ctx = ViewRenderContext {
                pane_id: 200,
                colors: &colors,
                synthetic_input: false,
            };
            app.ui(ui, &render_ctx);
        });

        let mut found_empty_state = false;
        for s in &output.shapes {
            match &s.shape {
                egui::Shape::Text(t) => {
                    if t.galley.job.text.contains("No matching files or contents") {
                        found_empty_state = true;
                    }
                }
                egui::Shape::Vec(v) => {
                    for inner in v {
                        if let egui::Shape::Text(t) = inner {
                            if t.galley.job.text.contains("No matching files or contents") {
                                found_empty_state = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        assert!(
            found_empty_state,
            "rendered shapes must contain 'No matching files or contents'"
        );

        // Exiting search returns to browsing and logs exit trace
        app.exit_search();
        assert!(!app.in_search);
        let logs_after_exit = logs.lines();
        assert!(
            logs_after_exit
                .iter()
                .any(|line| line.contains("file_browser: exiting search mode")),
            "exiting search mode must emit an info lifecycle trace"
        );
        assert!(
            !logs_after_exit
                .iter()
                .any(|line| line.contains("nonexistent_needle")),
            "search lifecycle traces must never log the raw query text on exit"
        );
    }
}
