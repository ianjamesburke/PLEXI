//! Built-in file-backed text editor pane.
//!
//! Thin adapter over the shared editor core (`src/editor/`): all editing —
//! movement, selection, clipboard, undo/redo, IME, mouse placement, indent,
//! smart backspace — flows through [`Document`] / [`EditorCommand`] via
//! [`EditorWidget`]. This file owns only file/note loading, frontmatter,
//! autosave, save errors, the find/replace bar, focus routing, and host
//! command surface.

use crate::app::view_trait::{DocumentLoad, KeyDisposition, View, ViewCommand, ViewRenderContext};
use crate::editor::preview::{self, LinkKind, LinkTarget, MarkdownLayoutCache};
use crate::editor::widget::{CodeTheme, EditorWidget, ImageCache, MarkdownTheme};
use crate::editor::{movement, Document, EditorCommand, EditorMode, SyntaxHighlighter, ViewState};
use crate::host::editor_positions::EditorPosition;
use crate::ui::dialog::{UnsavedChangesChoice, UnsavedChangesDialog};
use plexi_host_model::highlight::TokenKind;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_secs(2);
/// Mirrors the terminal pane name bar (`render_name_bar_and_tabs`): same
/// height and fill, so note panes and file panes match terminal chrome.
const NOTE_HEADER_BAR_HEIGHT: f32 = 20.0;
const FONT_SIZE_DEFAULT: f32 = 14.0;
const FONT_SIZE_MIN: f32 = 9.0;
const FONT_SIZE_MAX: f32 = 32.0;
const FIND_BAR_FONT_SIZE: f32 = 13.0;
/// Editor lines that must stay visible above the find bar; below this the
/// replace row collapses before the editor is squeezed further.
const FIND_EDITOR_MIN_LINES: f32 = 2.0;
/// Narrowest the replace input may get before the buttons stack below it.
const REPLACE_INPUT_MIN_W: f32 = 64.0;

struct FindBar {
    query: String,
    replace: String,
    /// Char-offset `(start, end)` ranges of each match in the document body.
    matches: Vec<(usize, usize)>,
    /// Index into `matches` for the current (highlighted) match.
    current: usize,
    /// One-shot: claim the find input as this pane's focused surface on the
    /// next render (via `claim_text_surface`; the reconciler grants it).
    claim_focus: bool,
    /// Last replace-row layout, kept only to log layout transitions.
    layout: Option<ReplaceLayout>,
}

impl FindBar {
    fn new() -> Self {
        Self {
            query: String::new(),
            replace: String::new(),
            matches: Vec::new(),
            current: 0,
            claim_focus: true,
            layout: None,
        }
    }

    fn recompute(&mut self, content: &str) {
        self.matches.clear();
        if self.query.is_empty() {
            return;
        }
        // Case folding per char (first lowercase mapping) keeps the folded
        // sequence the same length as the original, so match offsets are
        // valid char offsets into `content`.
        let fold = |s: &str| -> Vec<char> {
            s.chars()
                .map(|c| c.to_lowercase().next().unwrap_or(c))
                .collect()
        };
        let haystack = fold(content);
        let needle = fold(&self.query);
        if needle.is_empty() || needle.len() > haystack.len() {
            return;
        }
        let mut i = 0;
        while i + needle.len() <= haystack.len() {
            if haystack[i..i + needle.len()] == needle[..] {
                self.matches.push((i, i + needle.len()));
                i += needle.len();
            } else {
                i += 1;
            }
        }
        if self.current >= self.matches.len() && !self.matches.is_empty() {
            self.current = self.matches.len() - 1;
        }
    }

    fn advance(&mut self, forward: bool) {
        if self.matches.is_empty() {
            return;
        }
        if forward {
            self.current = (self.current + 1) % self.matches.len();
        } else {
            self.current = self
                .current
                .checked_sub(1)
                .unwrap_or(self.matches.len() - 1);
        }
    }
}

pub struct TextEditorView {
    path: PathBuf,
    /// Editable document. For notes this holds the body only — the
    /// frontmatter block is held in `note_header` and never shown.
    doc: Document,
    /// Viewport/scroll state for the editor widget.
    view: ViewState,
    /// Raw frontmatter block (both `---` fences, trailing newline) for files
    /// under the notes dir. Recomposed in front of the body on save.
    note_header: Option<String>,
    /// Display title parsed from `note_header` (empty when unset).
    note_title: String,
    /// True when `path` lives under `<config_dir>/notes/`.
    is_note: bool,
    /// Editor presentation/input mode, detected from `path` (extension) and
    /// note-ness. The core never inspects file metadata itself.
    mode: EditorMode,
    /// Syntax span source for code mode; `None` when the language is unknown
    /// to the bundled syntax set (plain-text fallback).
    highlighter: Option<SyntaxHighlighter>,
    /// Markdown block/inline layout cache for Live Preview; present only in
    /// Markdown mode.
    md_cache: Option<MarkdownLayoutCache>,
    last_edit: Option<Instant>,
    wants_close: bool,
    load_error: Option<String>,
    font_size: f32,
    /// Active find/replace bar, or `None` when dismissed.
    find_bar: Option<FindBar>,
    editor_focused: bool,
    /// True after Escape released the body editor back to pane-level
    /// navigation: the pane stays open and focused, but the editor stops
    /// claiming the pane's text surface so host pane-nav keys are no longer
    /// swallowed. Cleared when the user clicks back into the editor.
    input_released: bool,
    /// Set when the next `ui` pass must claim the editor surface: `Enter` or
    /// `i` re-entering from `input_released`, or a closed prompt.
    reclaim_editor_focus: bool,
    /// The key that re-entered edit mode. Its own events are removed before
    /// the editor reads this frame's input; text typed after it is kept.
    reentry_key: Option<egui::Key>,
    last_save_result: Option<String>,
    last_drop_result: Option<serde_json::Value>,
    /// Result of the most recent link activation (kind, target, outcome).
    last_link_activation: Option<serde_json::Value>,
    /// Host commands queued by link activation, drained by the host each
    /// frame via `take_pending_commands`.
    pending_commands: Vec<ViewCommand>,
    /// Inline Live Preview image textures (mtime-keyed reload inside).
    image_cache: ImageCache,
    /// This pane's host id, observed from the render context each frame.
    /// Anchors spawned link-target panes next to this note, not whatever
    /// pane happens to be focused at dispatch time.
    host_pane_id: Option<u64>,
    /// Agent change set for this file. Pending and stale sets are a preview;
    /// they do not replace the buffer.
    change_view: Option<ChangeView>,
    /// `(id, status)` of the committed or reverted set already applied here.
    applied_change: Option<(String, String)>,
    /// FNV-1a of the bytes last known to be on disk (loaded, saved or
    /// reloaded). `None` while the file is absent. Content, not mtime, decides
    /// whether a watcher event is an external change or our own write echo.
    disk_hash: Option<u64>,
    /// How the file on disk now disagrees with the buffer, shown in the header.
    external: Option<ExternalChange>,
    /// File-loss decision owned by the host modal focus layer.
    prompt: Option<Prompt>,
    pending_switch: Option<serde_json::Value>,
    /// Armed lazily from `service_external`; re-armed when `path` moves.
    watch: Option<(PathBuf, crate::host::path_watch::PathWatch)>,
    /// Associated workspace root when opened from a workspace context, used to
    /// switch between workspace and global `commands.toml` (stint 0878).
    workspace_root: Option<PathBuf>,
    /// Inline validation warnings/errors for `commands.toml` (stint 0883).
    commands_diagnostics: Vec<String>,
    binding_hint: Option<&'static str>,
    /// Set when `config.toml` is saved so the host reloads config immediately
    /// on the next frame (stint 0881).
    config_saved: bool,
}

/// The file changed on disk while the buffer held unsaved edits, or vanished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExternalChange {
    /// Disk content differs from what this buffer was based on, and the buffer
    /// is dirty. Neither side wins until the user chooses.
    Modified,
    /// The file was deleted or renamed away. The buffer is kept as is.
    Deleted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseIntent {
    Pane,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prompt {
    /// Cmd+S on a conflicted buffer: reload / overwrite / cancel.
    Overwrite,
    /// Leave a dirty buffer with Save, Discard or Cancel.
    /// `conflicted` swaps Save for Overwrite so a close never clobbers an
    /// external write unasked.
    Close {
        conflicted: bool,
        intent: CloseIntent,
    },
    Switch {
        conflicted: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChangeView {
    id: String,
    status: String,
    diff: String,
    conflict: Option<String>,
}

fn disk_differs_from_base(set: &crate::host::changes::ChangeSet) -> bool {
    match std::fs::read_to_string(&set.path) {
        Ok(text) => text != set.base_text,
        Err(_) => !set.base_text.is_empty(),
    }
}

fn pick_change_set(
    sets: &[crate::host::changes::ChangeSet],
) -> Option<crate::host::changes::ChangeSet> {
    let rank = |status: &str| match status {
        "pending" => 3,
        "stale" => 2,
        "committed" | "reverted" => 1,
        _ => 0,
    };
    let best = sets.iter().map(|set| rank(&set.status)).max().unwrap_or(0);
    if best == 0 {
        return None;
    }
    sets.iter().find(|set| rank(&set.status) == best).cloned()
}

impl TextEditorView {
    #[cfg(test)]
    pub fn new(path: PathBuf) -> Self {
        let read = std::fs::read_to_string(&path);
        Self::from_read(path, None, read)
    }

    /// Build the editor from one read of `path`. Whether the document loaded
    /// is decided from that read alone: a missing file opens as a new, empty
    /// document that did not load, even if the path appears afterwards.
    pub(crate) fn from_read(
        path: PathBuf,
        workspace_root: Option<PathBuf>,
        read: std::io::Result<String>,
    ) -> Self {
        let inferred_ws_root = workspace_root.or_else(|| {
            if path.file_name().and_then(|n| n.to_str()) == Some("commands.toml")
                && path != crate::cli::global_commands_path()
            {
                path.parent()
                    .and_then(|p| p.parent())
                    .map(Path::to_path_buf)
            } else {
                None
            }
        });
        let (raw, load_error, loaded) = match read {
            Ok(s) => (s, None, true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), None, false),
            Err(e) => (String::new(), Some(e.to_string()), false),
        };
        log::info!(
            "notes_editor: editor created for {:?} ({} bytes)",
            path,
            raw.len()
        );
        let is_note = crate::notes::tier_root_for_note(&path).is_some();
        log::info!(
            "notes_editor: editor chrome file_name={} note={is_note}",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "untitled".to_string()),
        );
        let disk_hash = loaded.then(|| fnv1a64(raw.as_bytes()));
        let mode = detect_mode(&path, is_note);
        let (note_header, content, note_title) = split_note(mode.is_markdown(), raw);
        log::info!(
            "notes_editor: mode selected {} for {:?}",
            mode.describe(),
            path
        );
        let highlighter = mode.language().and_then(SyntaxHighlighter::new);
        let md_cache = mode.is_markdown().then(MarkdownLayoutCache::default);
        let mut doc = Document::new(&content);
        let mut view = ViewState::default();
        if is_note {
            position_caret_at_end(&mut doc, &mut view);
        }
        let mut app = Self {
            path,
            doc,
            view,
            note_header,
            note_title,
            is_note,
            mode,
            highlighter,
            md_cache,
            last_edit: None,
            wants_close: false,
            load_error,
            font_size: FONT_SIZE_DEFAULT,
            find_bar: None,
            editor_focused: false,
            input_released: false,
            reclaim_editor_focus: false,
            reentry_key: None,
            last_save_result: None,
            last_drop_result: None,
            last_link_activation: None,
            pending_commands: Vec::new(),
            image_cache: ImageCache::default(),
            host_pane_id: None,
            change_view: None,
            applied_change: None,
            disk_hash,
            external: None,
            prompt: None,
            pending_switch: None,
            watch: None,
            workspace_root: inferred_ws_root,
            commands_diagnostics: Vec::new(),
            binding_hint: None,
            config_saved: false,
        };
        app.refresh_commands_diagnostics();
        app.restore_remembered_position();
        app
    }

    /// Test constructor: treat `path` as a note regardless of the machine's
    /// config dir, so note rendering is testable against temp files.
    #[cfg(test)]
    pub(crate) fn new_for_test_note(path: PathBuf) -> Self {
        let mut app = Self::new(path);
        let raw = app.composed();
        let (note_header, content, note_title) = split_note(true, raw);
        app.is_note = true;
        app.note_header = note_header;
        app.doc = Document::new(&content);
        app.note_title = note_title;
        app.mode = detect_mode(&app.path, true);
        app.highlighter = app.mode.language().and_then(SyntaxHighlighter::new);
        app.md_cache = app.mode.is_markdown().then(MarkdownLayoutCache::default);
        app
    }

    /// The row metric the widget quantized to the physical pixel grid on its
    /// last `show()` (stint 0529). Reads back the composited pane's value so
    /// the crispness gate can assert it is integer-physical after a real host
    /// render, not just in isolation.
    #[cfg(test)]
    pub(crate) fn test_view_line_height(&self) -> f32 {
        self.view.line_height
    }

    /// Park the viewport at a fractional scroll offset so the crispness gate
    /// can render the note mid-scroll — the case where an unsnapped scroll_y
    /// would push painted rows off the physical pixel grid (stint 0529).
    #[cfg(test)]
    pub(crate) fn test_set_scroll_y(&mut self, y: f32) {
        let line_count = self.doc.buffer().line_count();
        self.view.set_scroll_y(y, line_count);
    }

    /// Test accessor: the editor's [`ViewState`] for scroll/focus assertions.
    #[cfg(test)]
    pub(crate) fn test_view(&self) -> &ViewState {
        &self.view
    }

    /// Test accessor: the open find bar's query.
    #[cfg(test)]
    pub(crate) fn test_find_query(&self) -> Option<String> {
        self.find_bar.as_ref().map(|bar| bar.query.clone())
    }

    /// Test accessor: the document's current source line count.
    #[cfg(test)]
    pub(crate) fn test_line_count(&self) -> usize {
        self.doc.buffer().line_count()
    }

    /// Test accessor: the egui focus id for this pane's editor content
    /// surface, matching the id `show()` checks focus against.
    #[cfg(test)]
    pub(crate) fn test_content_focus_id(&self) -> egui::Id {
        egui::Id::new("text_editor_content").with(&self.path)
    }

    /// Flips Markdown presentation between Live Preview and source mode.
    /// Presentation only: document, selection, history, IME, and scroll
    /// anchor are untouched. No-op outside Markdown mode.
    fn toggle_preview_mode(&mut self) {
        if let EditorMode::Markdown { live_preview } = &mut self.mode {
            *live_preview = !*live_preview;
            log::info!(
                "notes_editor: preview mode changed -> {} for {:?}",
                self.mode.describe(),
                self.path
            );
        }
    }

    /// Pull the newest change set for this file into the pane.
    ///
    /// A pending set whose base matches the buffer becomes a diff preview and
    /// does not write. Buffer text that differs from that base is a conflict:
    /// the set is marked stale and the buffer is left alone. Accept and revert
    /// that land on disk update the buffer only when it still matches the
    /// revision those commands expected.
    pub(crate) fn apply_change_set(&mut self) -> bool {
        let sets = crate::host::changes::sets_for_path(&self.path);
        let Some(set) = pick_change_set(&sets) else {
            return self.set_change_view(None);
        };
        let body = self.composed();
        let diff = crate::host::changes::diff_for(&set);
        let diverged = body != set.base_text;
        let view = match set.status.as_str() {
            "pending" if diverged => {
                if let Err(error) =
                    crate::host::changes::mark_stale(&set.id, "unsaved editor buffer")
                {
                    log::warn!(
                        "changes: editor could not mark stale id={} path={}: {error}",
                        set.id,
                        set.path
                    );
                }
                Some(ChangeView {
                    id: set.id,
                    status: "stale".to_string(),
                    diff,
                    conflict: Some("unsaved".to_string()),
                })
            }
            "pending" if disk_differs_from_base(&set) => {
                if let Err(error) = crate::host::changes::mark_stale(&set.id, "disk changed") {
                    log::warn!(
                        "changes: editor could not mark stale id={} path={}: {error}",
                        set.id,
                        set.path
                    );
                }
                Some(ChangeView {
                    id: set.id,
                    status: "stale".to_string(),
                    diff,
                    conflict: None,
                })
            }
            "pending" => Some(ChangeView {
                id: set.id,
                status: "pending".to_string(),
                diff,
                conflict: None,
            }),
            "stale" => {
                let conflict = diverged.then(|| "unsaved".to_string());
                Some(ChangeView {
                    id: set.id,
                    status: "stale".to_string(),
                    diff,
                    conflict,
                })
            }
            "committed" => {
                if self.already_applied(&set.id, "committed") {
                    if body == set.proposed_text {
                        return self.set_change_view(None);
                    }
                    return false;
                }
                if body == set.proposed_text || body == set.base_text {
                    if body != set.proposed_text {
                        self.replace_body(&set.proposed_text);
                    }
                    self.applied_change = Some((set.id.clone(), "committed".to_string()));
                    log::info!(
                        "changes: editor buffer updated id={} path={} status=committed",
                        set.id,
                        set.path
                    );
                    return self.set_change_view(None);
                }
                log::info!(
                    "changes: editor kept local text id={} path={} status=committed",
                    set.id,
                    set.path
                );
                self.applied_change = Some((set.id.clone(), "committed".to_string()));
                Some(ChangeView {
                    id: set.id,
                    status: "stale".to_string(),
                    diff,
                    conflict: Some("unsaved".to_string()),
                })
            }
            "reverted" => {
                if self.already_applied(&set.id, "reverted") {
                    if body == set.base_text {
                        return self.set_change_view(None);
                    }
                    return false;
                }
                if body == set.base_text || body == set.proposed_text {
                    if body != set.base_text {
                        self.replace_body(&set.base_text);
                    }
                    self.applied_change = Some((set.id.clone(), "reverted".to_string()));
                    log::info!(
                        "changes: editor buffer updated id={} path={} status=reverted",
                        set.id,
                        set.path
                    );
                    return self.set_change_view(None);
                }
                log::info!(
                    "changes: editor kept local text id={} path={} status=reverted",
                    set.id,
                    set.path
                );
                self.applied_change = Some((set.id.clone(), "reverted".to_string()));
                Some(ChangeView {
                    id: set.id,
                    status: "stale".to_string(),
                    diff,
                    conflict: Some("unsaved".to_string()),
                })
            }
            _ => None,
        };
        let changed = self.set_change_view(view);
        if changed {
            if let Some(view) = &self.change_view {
                log::info!(
                    "changes: editor preview path={} id={} status={} conflict={}",
                    self.path.display(),
                    view.id,
                    view.status,
                    view.conflict.as_deref().unwrap_or("none")
                );
            }
        }
        changed
    }

    fn already_applied(&self, id: &str, status: &str) -> bool {
        self.applied_change
            .as_ref()
            .is_some_and(|(applied_id, applied_status)| {
                applied_id == id && applied_status == status
            })
    }

    fn set_change_view(&mut self, view: Option<ChangeView>) -> bool {
        if self.change_view == view {
            return false;
        }
        self.change_view = view;
        true
    }

    fn replace_body(&mut self, full_text: &str) {
        if self.mode.is_markdown() {
            let (header, content, title) = split_note(true, full_text.to_string());
            self.note_header = header;
            self.note_title = title;
            self.doc = Document::new(&content).succeeding(self.doc.revision());
        } else {
            self.doc = Document::new(full_text).succeeding(self.doc.revision());
        }
        self.view = ViewState::default();
        self.last_edit = None;
    }

    #[cfg(test)]
    pub(crate) fn test_set_unsaved(&mut self, text: &str) {
        self.doc = Document::new(text).succeeding(self.doc.revision());
        self.last_edit = Some(Instant::now());
    }

    /// Select from `anchor` to `head` (line, column pairs) without editing.
    #[cfg(test)]
    pub(crate) fn test_select(&mut self, anchor: (usize, usize), head: (usize, usize)) {
        self.doc
            .apply(EditorCommand::SetCursor(crate::editor::Cursor::new(
                anchor.0, anchor.1,
            )));
        self.doc
            .apply(EditorCommand::ExtendTo(crate::editor::Cursor::new(
                head.0, head.1,
            )));
    }

    /// Replace the buffer with `text` and press Cmd+S.
    #[cfg(test)]
    pub(crate) fn test_save(&mut self, text: &str) {
        self.test_set_unsaved(text);
        self.explicit_save();
    }

    #[cfg(test)]
    pub(crate) fn test_discard_unsaved(&mut self) {
        self.last_edit = None;
    }

    #[cfg(test)]
    pub(crate) fn test_check_disk(&mut self) -> bool {
        self.check_disk()
    }

    #[cfg(test)]
    pub(crate) fn accept_for_test(&mut self) {
        self.accept_visible_change();
    }

    #[cfg(test)]
    pub(crate) fn composed_for_test(&self) -> String {
        self.composed()
    }

    pub(crate) fn open_buffer(&self) -> crate::host::changes::OpenEditorBuffer {
        crate::host::changes::OpenEditorBuffer {
            path: self.path.display().to_string(),
            text: self.composed(),
            dirty: self.last_edit.is_some(),
        }
    }

    /// Accept is a pointer click on the banner. Keyboard input, including
    /// `pane key`, never reaches this path.
    fn accept_visible_change(&mut self) {
        let Some(id) = self.change_view.as_ref().map(|view| view.id.clone()) else {
            return;
        };
        let unsaved = self
            .change_view
            .as_ref()
            .is_some_and(|view| view.conflict.is_some())
            || crate::host::changes::sets_for_path(&self.path)
                .into_iter()
                .find(|set| set.id == id)
                .is_some_and(|set| self.composed() != set.base_text);
        if unsaved {
            if let Err(error) = crate::host::changes::mark_stale(&id, "unsaved editor buffer") {
                log::warn!("changes: editor could not mark stale id={id}: {error}");
            }
            log::info!("changes: editor accept refused id={id} reason=unsaved editor buffer");
            self.apply_change_set();
            return;
        }
        match crate::host::changes::commit_prepared(&id) {
            Ok(set) => {
                self.replace_body(&set.proposed_text);
                self.applied_change = Some((set.id.clone(), "committed".to_string()));
                self.change_view = None;
                log::info!("changes: editor accepted id={} path={}", set.id, set.path);
            }
            Err(error) => {
                log::info!("changes: editor accept refused id={id} error={error}");
                self.apply_change_set();
            }
        }
    }

    fn reject_visible_change(&mut self) {
        let Some(id) = self.change_view.as_ref().map(|view| view.id.clone()) else {
            return;
        };
        match crate::host::changes::reject_pending(&id) {
            Ok(set) => {
                self.change_view = None;
                log::info!("changes: editor rejected id={} path={}", set.id, set.path);
            }
            Err(error) => {
                log::info!("changes: editor reject refused id={id} error={error:?}");
            }
        }
    }

    fn show_change_banner(&mut self, ui: &mut egui::Ui, colors: &crate::ui::theme::Colors) {
        let Some(view) = self.change_view.clone() else {
            return;
        };
        let stale = view.status == "stale";
        let title = if stale {
            "Change set stale"
        } else {
            "Change set pending"
        };
        let title_color = if stale { colors.warning } else { colors.accent };
        ui.label(
            egui::RichText::new(format!("{title} {}", view.id))
                .size(crate::ui::style::TEXT_BODY)
                .color(title_color),
        );
        if view.conflict.is_some() {
            ui.label(
                egui::RichText::new("unsaved edits — accept refused")
                    .size(crate::ui::style::TEXT_CAPTION)
                    .color(colors.warning),
            );
        }
        ui.label(
            egui::RichText::new(&view.diff)
                .monospace()
                .size(crate::ui::style::TEXT_CAPTION)
                .color(colors.text_primary),
        );
        ui.horizontal(|ui| {
            if view.status == "pending" && view.conflict.is_none() {
                let accept = ui.add(
                    crate::ui::button::KitButton::new("Accept", colors)
                        .kind(crate::ui::button::ButtonKind::Primary)
                        .min_width(72.0),
                );
                // Pointer only. `clicked()` also reports keyboard activation,
                // and `pane key` must not accept a change set.
                if accept.clicked_by(egui::PointerButton::Primary) {
                    self.accept_visible_change();
                }
            }
            if view.status == "pending" || view.status == "stale" {
                let reject = ui.add(
                    crate::ui::button::KitButton::new("Reject", colors)
                        .kind(crate::ui::button::ButtonKind::Danger)
                        .min_width(72.0),
                );
                if reject.clicked_by(egui::PointerButton::Primary) {
                    self.reject_visible_change();
                }
            }
        });
    }

    /// Full on-disk document: frontmatter (when held out) + editable body.
    fn composed(&self) -> String {
        match &self.note_header {
            Some(header) => format!("{header}{}", self.doc.text()),
            None => self.doc.text(),
        }
    }

    /// Rewrite the frontmatter `title:` for this note and mark the buffer
    /// dirty so the next flush persists it. No-op for non-note files —
    /// renaming a pane must never inject YAML into arbitrary documents.
    fn apply_note_title(&mut self, title: &str) {
        if !self.is_note {
            return;
        }
        let updated = crate::notes::set_title_in_content(&self.composed(), title);
        let (note_header, content, note_title) = split_note(true, updated);
        self.note_header = note_header;
        if content != self.doc.text() {
            // Title rewrites only touch the header in practice; rebuild the
            // document (losing undo history) only if the body itself moved.
            self.doc = Document::new(&content);
        }
        self.note_title = note_title;
        self.last_edit = Some(Instant::now());
        log::info!(
            "notes_editor: note title set to {:?} for {:?}",
            self.note_title,
            self.path
        );

        if !title.trim().is_empty() {
            if let Some(parent) = self.path.parent() {
                let slug = slugify_title(title);
                let new_path = parent.join(format!("{slug}.md"));
                if new_path != self.path && !new_path.exists() {
                    match std::fs::rename(&self.path, &new_path) {
                        Ok(()) => {
                            log::info!(
                                "notes_editor: renamed note {:?} -> {:?}",
                                self.path,
                                new_path
                            );
                            self.path = new_path;
                        }
                        Err(e) => {
                            log::warn!(
                                "notes_editor: failed to rename {:?} -> {:?}: {e}",
                                self.path,
                                new_path
                            );
                        }
                    }
                } else if new_path.exists() && new_path != self.path {
                    log::warn!(
                        "notes_editor: skipping rename, target already exists: {:?}",
                        new_path
                    );
                }
            }
        }
    }

    /// Re-reads the file after a watcher event. Equal content is our own write
    /// echo. A clean buffer follows the disk; a dirty one never silently picks
    /// a winner.
    fn check_disk(&mut self) -> bool {
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.disk_hash.is_some() && self.external != Some(ExternalChange::Deleted) {
                    log::info!("notes_editor: file deleted on disk path={:?}", self.path);
                    self.external = Some(ExternalChange::Deleted);
                    return true;
                }
                return false;
            }
            Err(e) => {
                log::warn!(
                    "notes_editor: cannot re-read {:?} after external change: {e}",
                    self.path
                );
                return false;
            }
        };
        let hash = fnv1a64(raw.as_bytes());
        if self.disk_hash == Some(hash) && self.external != Some(ExternalChange::Deleted) {
            return false;
        }
        if self.last_edit.is_none() {
            log::info!(
                "notes_editor: reloading clean buffer after external change path={:?} bytes={}",
                self.path,
                raw.len()
            );
            self.reload_from(raw, Some(hash));
            return true;
        }
        // Dirty: if the disk now equals what we hold, there is nothing to resolve.
        if self.composed() == raw {
            self.last_edit = None;
            self.disk_hash = Some(hash);
            self.external = None;
            return true;
        }
        if self.external == Some(ExternalChange::Modified) && self.disk_hash == Some(hash) {
            return false;
        }
        log::info!(
            "notes_editor: external change conflicts with unsaved edits path={:?}",
            self.path
        );
        self.disk_hash = Some(hash);
        self.external = Some(ExternalChange::Modified);
        if let Some(Prompt::Close { conflicted, .. } | Prompt::Switch { conflicted }) =
            &mut self.prompt
        {
            *conflicted = true;
        }
        true
    }

    /// Replaces the buffer with `raw` from disk, keeping the caret byte offset
    /// and scroll position as close as the new text allows.
    fn reload_from(&mut self, raw: String, hash: Option<u64>) {
        let caret = self.caret_byte();
        let scroll = self.view.scroll_y;
        let (note_header, content, note_title) = split_note(self.mode.is_markdown(), raw);
        self.note_header = note_header;
        self.note_title = note_title;
        self.doc = Document::new(&content).succeeding(self.doc.revision());
        let mut at = caret.min(content.len());
        while !content.is_char_boundary(at) {
            at -= 1;
        }
        self.select_byte_range(&(at..at));
        let line_count = self.doc.buffer().line_count();
        self.view.set_scroll_y(scroll, line_count);
        self.last_edit = None;
        self.disk_hash = hash;
        self.external = None;
        if let Some(bar) = &mut self.find_bar {
            bar.recompute(&content);
        }
        self.refresh_commands_diagnostics();
    }

    /// Where this file was left: selection, viewport top and horizontal
    /// scroll, keyed by the disk content they describe. `None` while the
    /// buffer is not that content (unsaved edits, an external change, a load
    /// error or a missing file), since no hash would identify it (stint 1236).
    fn current_position(&self) -> Option<EditorPosition> {
        if self.last_edit.is_some() || self.external.is_some() {
            return None;
        }
        Some(EditorPosition {
            selection: self.doc.selection(),
            scroll_top: self.view.anchor.cursor,
            scroll_offset: self.view.anchor.offset,
            scroll_x: self.view.scroll_x,
            content_hash: self.disk_hash?,
        })
    }

    /// Puts the caret, selection and viewport back where `position` says.
    /// Selection only: the buffer and its history are untouched.
    fn apply_position(&mut self, position: &EditorPosition, source: &str) {
        self.doc
            .apply(EditorCommand::SetCursor(position.selection.anchor));
        self.doc
            .apply(EditorCommand::ExtendTo(position.selection.head));
        self.view.anchor = crate::editor::view::ScrollAnchor {
            cursor: position.scroll_top,
            offset: position.scroll_offset,
        };
        self.view.scroll_x = position.scroll_x.max(0.0);
        self.view.pending_reveal = None;
        self.view.resolve_scroll(self.doc.buffer().line_count());
        log::info!(
            "text_editor: position restored from {source} path={:?} caret={}:{} top_line={}",
            self.path,
            position.selection.head.line,
            position.selection.head.column,
            position.scroll_top.line
        );
    }

    /// Opens a file just loaded clean from disk at its remembered position.
    /// Notes keep landing at the end of the document (stint 0544), so they
    /// neither read nor write the store.
    fn restore_remembered_position(&mut self) {
        if self.is_note || self.last_edit.is_some() {
            return;
        }
        let Some(hash) = self.disk_hash else {
            return;
        };
        if let Some(position) = crate::host::editor_positions::lookup(&self.path, hash) {
            self.apply_position(&position, "position_store");
        }
    }

    /// Records where this file was left as the document lifecycle ends
    /// (pane close, switching to another file).
    fn remember_position(&self) {
        if self.is_note {
            return;
        }
        if let Some(position) = self.current_position() {
            crate::host::editor_positions::remember(&self.path, position);
        }
    }

    /// Applies the position saved in this pane's own state (host restart).
    /// The caller has already made `self.path` the state's file.
    fn restore_pane_position(&mut self, state: &serde_json::Value) {
        let Some(raw) = state.get("position") else {
            return;
        };
        let position: EditorPosition = match serde_json::from_value(raw.clone()) {
            Ok(position) => position,
            Err(e) => {
                log::warn!(
                    "text_editor: saved pane position for {:?} does not parse ({e}); keeping the default position",
                    self.path
                );
                return;
            }
        };
        if self.last_edit.is_some() || self.disk_hash != Some(position.content_hash) {
            log::info!(
                "text_editor: saved pane position not applied path={:?} (file changed since it was recorded)",
                self.path
            );
            return;
        }
        self.apply_position(&position, "pane_state");
    }

    pub(crate) fn is_commands_file(&self) -> bool {
        self.path.file_name().and_then(|n| n.to_str()) == Some("commands.toml")
    }

    #[cfg(test)]
    pub(crate) fn is_input_released(&self) -> bool {
        self.input_released
    }

    pub(crate) fn is_config_file(&self) -> bool {
        self.path.file_name().and_then(|n| n.to_str()) == Some("config.toml")
    }

    pub(crate) fn commands_scope(&self) -> Option<crate::cli::UserCommandScope> {
        if !self.is_commands_file() {
            return None;
        }
        let global_path = crate::cli::global_commands_path();
        if self.path == global_path
            || note_path_identity(&self.path) == note_path_identity(&global_path)
        {
            Some(crate::cli::UserCommandScope::Global)
        } else {
            Some(crate::cli::UserCommandScope::Workspace)
        }
    }

    fn alternate_commands_target(&self) -> Option<(PathBuf, crate::cli::UserCommandScope)> {
        match self.commands_scope()? {
            crate::cli::UserCommandScope::Workspace => Some((
                crate::cli::global_commands_path(),
                crate::cli::UserCommandScope::Global,
            )),
            crate::cli::UserCommandScope::Global => {
                let root = self
                    .workspace_root
                    .clone()
                    .or_else(crate::config::adopted_workspace_root)?;
                let ws_path = root.join(crate::cli::commands_file());
                let global_path = crate::cli::global_commands_path();
                if ws_path == global_path
                    || note_path_identity(&ws_path) == note_path_identity(&global_path)
                {
                    None
                } else {
                    Some((ws_path, crate::cli::UserCommandScope::Workspace))
                }
            }
        }
    }

    pub(crate) fn switch_commands_scope_in_place(&mut self) -> bool {
        let Some((_, target_scope)) = self.alternate_commands_target() else {
            return false;
        };
        let target_path = match target_scope {
            crate::cli::UserCommandScope::Global => crate::cli::ensure_commands_file(None),
            crate::cli::UserCommandScope::Workspace => {
                let Some(root) = self
                    .workspace_root
                    .clone()
                    .or_else(crate::config::adopted_workspace_root)
                else {
                    return false;
                };
                crate::cli::ensure_commands_file(Some(&root))
            }
        };
        log::info!(
            "text_editor: switching commands.toml scope to {} ({})",
            target_scope.as_str(),
            target_path.display()
        );
        self.restore_state(&serde_json::json!({
            "path": target_path.to_string_lossy(),
        }));
        self.reclaim_editor_focus = true;
        true
    }

    fn refresh_commands_diagnostics(&mut self) {
        if self.is_commands_file() {
            self.commands_diagnostics =
                crate::config::validate_commands_from_str(&self.composed(), &self.path)
                    .into_iter()
                    .map(|d| d.to_string())
                    .collect();
        } else {
            self.commands_diagnostics.clear();
        }
    }

    fn show_commands_diagnostics_banner(
        &self,
        ui: &mut egui::Ui,
        colors: &crate::ui::theme::Colors,
    ) {
        if self.commands_diagnostics.is_empty() {
            return;
        }
        for diag in &self.commands_diagnostics {
            ui.horizontal_wrapped(|ui| {
                ui.add_space(crate::ui::style::SPACE_SM);
                ui.label(
                    egui::RichText::new(format!("⚠ {diag}"))
                        .size(crate::ui::style::TEXT_CAPTION)
                        .color(colors.warning),
                );
            });
        }
    }

    /// The reason the last save failed, while its edits are still unsaved.
    fn show_save_error_banner(&self, ui: &mut egui::Ui, colors: &crate::ui::theme::Colors) {
        let Some(error) = self
            .last_save_result
            .as_deref()
            .filter(|_| self.last_edit.is_some())
            .and_then(|result| result.strip_prefix("error: "))
        else {
            return;
        };
        ui.horizontal_wrapped(|ui| {
            ui.add_space(crate::ui::style::SPACE_SM);
            ui.label(
                egui::RichText::new(format!("⚠ Save failed: {error}"))
                    .size(crate::ui::style::TEXT_CAPTION)
                    .color(colors.danger),
            );
        });
    }

    fn toggle_comment(&mut self) -> bool {
        let Some(token) = self.mode.line_comment_token() else {
            return false;
        };
        let rev_before = self.doc.revision();
        self.doc
            .apply(EditorCommand::ToggleComment(token.to_string()));
        if self.doc.revision() != rev_before {
            self.last_edit = Some(Instant::now());
            let text = self.doc.text();
            if let Some(bar) = &mut self.find_bar {
                bar.recompute(&text);
            }
            log::info!(
                "text_editor: toggled line comment ({token}) for {:?}",
                self.path
            );
        }
        true
    }

    fn open_prompt(&mut self, prompt: Prompt) {
        log::info!(
            "text_editor: unsaved dialog opened path={:?} reason={prompt:?}",
            self.path
        );
        self.prompt = Some(prompt);
    }

    fn request_leave(&mut self, intent: CloseIntent) -> bool {
        // A pane-close request cannot take over an outstanding quit prompt.
        if matches!(
            self.prompt,
            Some(Prompt::Close {
                intent: CloseIntent::Quit,
                ..
            })
        ) {
            return false;
        }
        if self.wants_close || self.last_edit.is_none() {
            return true;
        }
        // Notes autosave. A file opened by path or with a disk conflict asks.
        let conflicted = self.external == Some(ExternalChange::Modified);
        if self.is_note && !conflicted {
            self.flush();
            if self.last_edit.is_none() {
                return true;
            }
        }
        self.pending_switch = None;
        self.open_prompt(Prompt::Close { conflicted, intent });
        false
    }

    fn apply_prompt_choice(&mut self, choice: UnsavedChangesChoice) -> bool {
        let Some(prompt) = self.prompt else {
            return false;
        };
        let conflicted = matches!(
            prompt,
            Prompt::Overwrite
                | Prompt::Close {
                    conflicted: true,
                    ..
                }
                | Prompt::Switch { conflicted: true }
        );
        use UnsavedChangesChoice::*;
        if matches!(choice, Save) && conflicted
            || matches!(choice, Overwrite) && !conflicted
            || matches!(choice, Reload) && prompt != Prompt::Overwrite
            || matches!(choice, Discard) && prompt == Prompt::Overwrite
        {
            return false;
        }
        log::info!(
            "text_editor: unsaved dialog choice path={:?} choice={choice:?}",
            self.path
        );
        match choice {
            Cancel => {
                self.prompt = None;
                self.pending_switch = None;
                self.reclaim_editor_focus = true;
                return true;
            }
            Reload => self.reload_from_disk(),
            Overwrite => self.write_buffer(Durability::Fsync),
            Save => self.flush(),
            Discard
                if matches!(
                    prompt,
                    Prompt::Close {
                        intent: CloseIntent::Quit,
                        ..
                    }
                ) =>
            {
                self.discard_quit_edits();
            }
            Discard => self.last_edit = None,
        }
        // A failed write/reload keeps both the buffer and its pending leave
        // operation. The same dialog offers retry, discard or cancel.
        if self.last_edit.is_some() {
            return true;
        }
        self.prompt = None;
        match prompt {
            Prompt::Close {
                intent: CloseIntent::Pane,
                ..
            } => self.wants_close = true,
            Prompt::Close {
                intent: CloseIntent::Quit,
                ..
            } => {}
            Prompt::Switch { .. } => {
                if let Some(state) = self.pending_switch.take() {
                    self.restore_state(&state);
                }
            }
            Prompt::Overwrite => self.reclaim_editor_focus = true,
        }
        true
    }

    fn reload_from_disk(&mut self) {
        match std::fs::read_to_string(&self.path) {
            Ok(raw) => {
                let hash = fnv1a64(raw.as_bytes());
                log::info!(
                    "notes_editor: reload chosen over unsaved edits path={:?}",
                    self.path
                );
                self.reload_from(raw, Some(hash));
            }
            Err(e) => {
                log::warn!("notes_editor: reload failed path={:?}: {e}", self.path);
                self.last_save_result = Some(format!("error: {e}"));
            }
        }
    }

    fn discard_quit_edits(&mut self) {
        // The pane stays open if a later editor cancels the quit. Restore its
        // contents so the discarded text cannot look like a saved buffer.
        let (raw, hash, load_error) = match std::fs::read_to_string(&self.path) {
            Ok(raw) => {
                let hash = fnv1a64(raw.as_bytes());
                (raw, Some(hash), None)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), None, None),
            Err(e) => {
                log::warn!(
                    "notes_editor: cannot reload after discard path={:?}: {e}",
                    self.path
                );
                (String::new(), None, Some(e.to_string()))
            }
        };
        self.reload_from(raw, hash);
        self.load_error = load_error;
        self.last_save_result = None;
    }

    /// Whether saving deletes the file instead. Never for a symlink: the edit
    /// belongs to its target, and deleting would only remove the link.
    fn is_effectively_empty(&self) -> bool {
        !self.path.is_symlink() && content_is_effectively_empty(&self.path, &self.composed())
    }

    /// Durable save: full atomic write with fsync. Used when the document
    /// lifecycle ends (pane close, file switch).
    fn flush(&mut self) {
        self.flush_with(Durability::Fsync);
    }

    /// Debounced autosave: atomic temp+rename without fsync, so the render
    /// thread never blocks on a 1-10ms APFS fsync between keystrokes. Crash
    /// safety is preserved (rename is atomic — readers see old or new, never
    /// partial); only power-loss durability is deferred to the next durable
    /// flush.
    fn autosave(&mut self) {
        self.flush_with(Durability::Fast);
    }

    /// Runs the debounced autosave when the last edit is old enough. Called
    /// every rendered frame; extracted so tests can drive the race directly.
    fn maybe_autosave(&mut self) {
        // Only notes autosave. A file opened by path is written by Cmd+S.
        if self.prompt.is_some() || !self.is_note || self.external == Some(ExternalChange::Modified)
        {
            return;
        }
        if let Some(t) = self.last_edit {
            if t.elapsed() >= DEBOUNCE {
                self.autosave();
            }
        }
    }

    /// Cmd+S. A clean buffer is a no-op, a conflicted one asks first.
    fn explicit_save(&mut self) {
        if self.last_edit.is_none() {
            log::info!(
                "notes_editor: save on clean buffer is a no-op path={:?}",
                self.path
            );
            return;
        }
        if self.external == Some(ExternalChange::Modified) {
            log::info!(
                "notes_editor: save blocked by external change path={:?}",
                self.path
            );
            self.open_prompt(Prompt::Overwrite);
            return;
        }
        self.flush();
    }

    fn flush_with(&mut self, durability: Durability) {
        if self.external == Some(ExternalChange::Modified) {
            log::warn!(
                "notes_editor: write refused, disk changed under unsaved edits path={:?}",
                self.path
            );
            return;
        }
        self.write_buffer(durability);
    }

    /// Writes the buffer unconditionally (the conflict check lives in
    /// `flush_with`). Empty notes inside a tier are deleted instead.
    fn write_buffer(&mut self, durability: Durability) {
        // Empty content → delete the file rather than writing an empty document.
        if self.is_effectively_empty() {
            if self.path.exists() {
                if let Err(e) = std::fs::remove_file(&self.path) {
                    log::warn!(
                        "notes_editor: failed to delete empty note {:?}: {e}",
                        self.path
                    );
                    self.last_edit = Some(Instant::now());
                    self.last_save_result = Some(format!("error: {e}"));
                    return;
                } else {
                    log::info!("notes_editor: deleted empty note {:?}", self.path);
                    self.last_edit = None;
                    self.disk_hash = None;
                    self.external = None;
                }
            } else {
                self.last_edit = None;
            }
            self.last_save_result = Some("ok".to_string());
            log::info!(
                "notes_editor: semantic save completed path={:?} bytes=0 result=ok",
                self.path
            );
            return;
        }
        let document = self.composed();
        match write_note_atomically(&self.path, document.as_bytes(), durability) {
            Ok(()) => {
                self.last_edit = None;
                self.disk_hash = Some(fnv1a64(document.as_bytes()));
                self.external = None;
                self.last_save_result = Some("ok".to_string());
                self.refresh_commands_diagnostics();
                if self.is_config_file() {
                    self.config_saved = true;
                }
                log::info!(
                    "notes_editor: semantic save completed path={:?} bytes={} result=ok",
                    self.path,
                    document.len()
                );
            }
            Err(e) => {
                self.last_edit = Some(Instant::now());
                self.last_save_result = Some(format!("error: {e}"));
                log::warn!("notes_editor: save failed for {:?}: {e}", self.path);
            }
        }
    }

    /// Selects match `range` in the document and scrolls it into view.
    /// Pure selection commands — never dirties the buffer.
    fn select_match(&mut self, range: (usize, usize)) {
        let start = movement::char_to_cursor(self.doc.buffer(), range.0);
        let end = movement::char_to_cursor(self.doc.buffer(), range.1);
        self.doc.apply(EditorCommand::SetCursor(start));
        self.doc.apply(EditorCommand::ExtendTo(end));
        self.view.pending_reveal = Some(crate::editor::view::Reveal { start, end });
        log::info!(
            "notes_editor: find reveal chars {}..{} lines {}..{}",
            range.0,
            range.1,
            start.line,
            end.line
        );
    }

    /// Reveals the caret after an edit. A queued match reveal would address
    /// the buffer as it was before the edit, so the caret replaces it.
    fn reveal_caret(&mut self) {
        self.view.pending_reveal = Some(crate::editor::view::Reveal::caret(self.doc.cursor()));
    }

    /// Replaces the current match with the bar's replacement text through the
    /// shared model (selection replace = one undoable transaction).
    fn replace_current(&mut self) {
        let Some(bar) = &mut self.find_bar else {
            return;
        };
        let Some(&range) = bar.matches.get(bar.current) else {
            return;
        };
        let replacement = bar.replace.clone();
        self.select_match(range);
        self.doc.apply(EditorCommand::InsertText(replacement));
        self.reveal_caret();
        self.last_edit = Some(Instant::now());
        let text = self.doc.text();
        if let Some(bar) = &mut self.find_bar {
            bar.recompute(&text);
        }
        log::info!("notes_editor: replaced current find match");
    }

    /// Replaces every match, back to front so earlier offsets stay valid.
    fn replace_all(&mut self) {
        let Some(bar) = &mut self.find_bar else {
            return;
        };
        if bar.matches.is_empty() {
            return;
        }
        let replacement = bar.replace.clone();
        let ranges: Vec<(usize, usize)> = bar.matches.iter().copied().rev().collect();
        let count = ranges.len();
        for range in ranges {
            self.select_match(range);
            self.doc
                .apply(EditorCommand::InsertText(replacement.clone()));
        }
        self.reveal_caret();
        self.last_edit = Some(Instant::now());
        let text = self.doc.text();
        if let Some(bar) = &mut self.find_bar {
            bar.recompute(&text);
        }
        log::info!("notes_editor: replace-all rewrote {count} matches");
    }

    /// Caret position as a byte offset into the document body.
    fn caret_byte(&self) -> usize {
        let text = self.doc.text();
        let caret_char = movement::cursor_to_char(self.doc.buffer(), self.doc.cursor());
        text.char_indices()
            .nth(caret_char)
            .map_or(text.len(), |(i, _)| i)
    }

    /// Selects `range` (document byte offsets) and scrolls it into view.
    fn select_byte_range(&mut self, range: &std::ops::Range<usize>) {
        let text = self.doc.text();
        let start_char = text[..range.start].chars().count();
        let end_char = start_char + text[range.start..range.end].chars().count();
        self.select_match((start_char, end_char));
    }

    /// Inserts `text` at the caret (replacing any selection) as exactly one
    /// undo step: the surrounding `SetCursor`s break typing coalescing on
    /// both sides without moving the caret.
    fn insert_isolated(&mut self, text: String) {
        if !self.doc.selection().is_range() {
            // Break typing coalescing without disturbing a selection (a
            // selection replace never coalesces on its own).
            self.doc.apply(EditorCommand::SetCursor(self.doc.cursor()));
        }
        self.doc.apply(EditorCommand::InsertText(text));
        self.doc.apply(EditorCommand::SetCursor(self.doc.cursor()));
        self.last_edit = Some(Instant::now());
    }

    /// Ctrl+K: with the caret inside an existing link, selects its
    /// destination for editing; otherwise wraps the selection (or an empty
    /// caret) in `[…](url)` with the `url` placeholder selected. One undo
    /// step either way.
    fn create_or_edit_link(&mut self) {
        let text = self.doc.text();
        let caret_b = self.caret_byte();
        let existing = preview::link_targets(&text)
            .into_iter()
            .find(|l| l.bytes.contains(&caret_b) || l.bytes.end == caret_b);
        if let Some(link) = existing {
            let slice = &text[link.bytes.clone()];
            let dest_range = match link.kind {
                LinkKind::Wiki => link.bytes.start + 2..link.bytes.end - 2,
                LinkKind::Markdown => match slice.find("](") {
                    Some(i) => link.bytes.start + i + 2..link.bytes.end - 1,
                    None => link.bytes.clone(),
                },
                LinkKind::Autolink | LinkKind::BareUrl => link.bytes.clone(),
            };
            self.select_byte_range(&dest_range);
            log::info!(
                "notes_editor: link edit — selected destination of {:?}",
                link.dest
            );
            return;
        }
        let selected = self.doc.selected_text();
        let insert = format!("[{selected}](url)");
        self.insert_isolated(insert);
        // Select the `url` placeholder (3 chars before the closing paren).
        let caret_char = movement::cursor_to_char(self.doc.buffer(), self.doc.cursor());
        self.select_match((caret_char - 4, caret_char - 1));
        log::info!(
            "notes_editor: link created around {} selected chars",
            selected.chars().count()
        );
    }

    /// Selects the next/previous link relative to the caret, wrapping.
    fn focus_visible_link(&mut self, forward: bool) {
        let text = self.doc.text();
        let links = preview::link_targets(&text);
        if links.is_empty() {
            log::info!("notes_editor: focus link — no links in document");
            return;
        }
        let caret_b = self.caret_byte();
        let target = if forward {
            links
                .iter()
                .find(|l| l.bytes.start >= caret_b)
                .unwrap_or(&links[0])
        } else {
            links
                .iter()
                .rev()
                .find(|l| l.bytes.end < caret_b)
                .unwrap_or_else(|| links.last().expect("non-empty"))
        };
        let bytes = target.bytes.clone();
        log::info!(
            "notes_editor: focus {} link -> {:?}",
            if forward { "next" } else { "prev" },
            target.dest
        );
        self.select_byte_range(&bytes);
    }

    /// Keyboard link activation: the link containing the caret, if any.
    fn activate_link_at_caret(&mut self) {
        let text = self.doc.text();
        let caret_b = self.caret_byte();
        let link = preview::link_targets(&text)
            .into_iter()
            .find(|l| l.bytes.contains(&caret_b) || l.bytes.end == caret_b);
        match link {
            Some(link) => self.activate_link(&link),
            None => {
                log::info!("notes_editor: link activation — no link at caret");
                self.last_link_activation = Some(serde_json::json!({
                    "outcome": "no_link_at_caret",
                }));
            }
        }
    }

    /// Activates a link: external http(s) URLs go through the scheme-validated
    /// host opener; wiki and relative links resolve against the notes
    /// collection / note directory and open the target note. Missing or
    /// ambiguous targets surface deterministically — a file is never created.
    fn activate_link(&mut self, link: &LinkTarget) {
        let kind = match link.kind {
            LinkKind::Markdown => "markdown",
            LinkKind::Autolink => "autolink",
            LinkKind::BareUrl => "bare_url",
            LinkKind::Wiki => "wiki",
        };
        let (outcome, detail) = if link.dest.contains("://") {
            match crate::app::canvas_bindings::open_http_url(&link.dest) {
                Ok(()) => ("opened_external".to_string(), None),
                Err(e) => ("open_failed".to_string(), Some(e)),
            }
        } else if link.kind == LinkKind::Wiki {
            self.resolve_wiki_link(&link.dest)
        } else {
            self.resolve_relative_link(&link.dest)
        };
        log::info!(
            "notes_editor: link activation kind={kind} target={:?} outcome={outcome}{}",
            link.dest,
            detail
                .as_deref()
                .map(|d| format!(" detail={d}"))
                .unwrap_or_default()
        );
        self.last_link_activation = Some(serde_json::json!({
            "kind": kind,
            "target": link.dest,
            "outcome": outcome,
            "detail": detail,
        }));
    }

    /// Resolves `[[name]]` against the note's own tier and the global tier. A
    /// unique match opens that note; a name present in more than one place is
    /// reported as ambiguous rather than resolved to an arbitrary winner; a
    /// missing target is created as a blank note in the note's own tier and
    /// opened (standard wiki behavior — see [`Self::create_wiki_note`]).
    fn resolve_wiki_link(&mut self, name: &str) -> (String, Option<String>) {
        // Candidate tiers, in precedence-free order: the note's own tier first
        // (so a new target is created beside its sibling), then the global tier.
        // Documents accumulate and nothing shadows, so a name present in both is
        // genuine ambiguity — reported, never silently resolved to one of them.
        let own_tier = crate::notes::tier_root_for_note(&self.path);
        let global_tier = crate::notes::global_notes_dir();
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(tier) = own_tier.clone() {
            candidates.push(tier);
        }
        if !candidates.iter().any(|dir| dir == &global_tier) {
            candidates.push(global_tier.clone());
        }

        let mut matches: Vec<PathBuf> = Vec::new();
        for tier in &candidates {
            match wiki_matches_in_tier(tier, name) {
                Ok(found) => matches.extend(found),
                Err(e) => return ("missing".to_string(), Some(e)),
            }
        }
        matches.sort();
        matches.dedup();

        // A missing target is created in the note's own tier, or the global tier
        // for a Markdown file that belongs to no tier.
        let create_in = own_tier.unwrap_or(global_tier);
        match matches.len() {
            0 => self.create_wiki_note(&create_in, name),
            1 => {
                self.open_note_pane(&matches[0]);
                ("opened_note".to_string(), None)
            }
            n => (
                "ambiguous".to_string(),
                Some(format!(
                    "{n} notes named {name:?}: {}",
                    matches
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            ),
        }
    }

    /// Creates the missing wiki target `<notes_dir>/<name>.md` as a blank note
    /// and opens it. `name` may carry subdirectories (`[[project/idea]]`); the
    /// parent is created as needed. The write is contained to `notes_dir` — a
    /// target whose real parent escapes the notes collection (e.g. `../`) is
    /// refused rather than written outside the sandbox. On any I/O failure the
    /// operation, path, and error are logged and surfaced as `create_failed`.
    fn create_wiki_note(&mut self, notes_dir: &Path, name: &str) -> (String, Option<String>) {
        let target = notes_dir.join(format!("{name}.md"));
        let Some(parent) = target.parent().map(Path::to_path_buf) else {
            return (
                "create_failed".to_string(),
                Some(format!("wiki target {target:?} has no parent directory")),
            );
        };
        // Containment: the new note must live inside the notes collection.
        let normalized_parent = note_path_identity(&parent);
        let notes_root = note_path_identity(notes_dir);
        if !normalized_parent.starts_with(&notes_root) {
            return (
                "create_failed".to_string(),
                Some(format!(
                    "wiki target {name:?} escapes the notes directory {notes_dir:?}"
                )),
            );
        }
        // A nested target (`[[project/idea]]`) is not found by the stem-only
        // scan even when `project/idea.md` already exists, so guard against
        // truncating a real note: if the file is already there, open it.
        if target.exists() {
            log::info!("notes_editor: wiki target {target:?} already exists — opening it");
            self.open_note_pane(&target);
            return ("opened_note".to_string(), None);
        }
        if let Err(e) = std::fs::create_dir_all(&parent) {
            log::error!("notes_editor: create_wiki_note mkdir {parent:?} failed: {e}");
            return (
                "create_failed".to_string(),
                Some(format!("create dir {parent:?}: {e}")),
            );
        }
        if let Err(e) = std::fs::write(&target, "") {
            log::error!("notes_editor: create_wiki_note write {target:?} failed: {e}");
            return (
                "create_failed".to_string(),
                Some(format!("write {target:?}: {e}")),
            );
        }
        log::info!("notes_editor: created blank wiki note {target:?} for [[{name}]]");
        self.open_note_pane(&target);
        ("created_note".to_string(), None)
    }

    /// Resolves a relative/absolute non-URL link against this note's
    /// directory. Never creates the target.
    fn resolve_relative_link(&mut self, dest: &str) -> (String, Option<String>) {
        let base = self.path.parent().unwrap_or_else(|| Path::new("."));
        let candidate = if Path::new(dest).is_absolute() {
            PathBuf::from(dest)
        } else {
            base.join(dest)
        };
        let resolved = note_path_identity(&candidate);
        if resolved.is_file() {
            self.open_note_pane(&resolved);
            ("opened_note".to_string(), None)
        } else {
            (
                "missing".to_string(),
                Some(format!("no file at {}", resolved.display())),
            )
        }
    }

    /// Queues a host command to open `path` in a new text-editor pane,
    /// anchored to this pane so the split lands next to the source note.
    fn open_note_pane(&mut self, path: &Path) {
        self.pending_commands.push(ViewCommand::SpawnPane {
            type_id: "text-editor".to_string(),
            layout: "split_h".to_string(),
            args: vec![path.to_string_lossy().into_owned()],
            from_pane_id: self.host_pane_id,
            request_id: None,
            target_context: None,
            emitter: None,
        });
    }
}

/// Detects the editor mode from file metadata: notes and Markdown extensions
/// get [`EditorMode::Markdown`]; recognized source-code extensions get
/// [`EditorMode::Code`] with the extension as the language identifier;
/// everything else is plain text. The editor core only ever receives the
/// resulting mode/identifier — it never inspects paths.
/// Source-code extensions the editor opens in [`EditorMode::Code`] with syntax
/// chrome. Also part of the builtin text-editor's file-open claim
/// ([`is_text_editable_ext`]).
const CODE_EXTENSIONS: &[&str] = &[
    "rs", "py", "js", "ts", "jsx", "tsx", "json", "toml", "yaml", "yml", "sh", "bash", "zsh", "c",
    "h", "cpp", "hpp", "cc", "go", "rb", "java", "html", "css", "xml", "lua", "swift", "sql",
    "php",
];

/// Plain-text/prose extensions the editor opens in Markdown or plain mode, in
/// addition to [`CODE_EXTENSIONS`].
const TEXT_EXTENSIONS: &[&str] = &["md", "markdown", "txt", "text", "log", "csv", "conf", "ini"];

/// Whether the builtin text-editor should own opens for `ext` (case-insensitive,
/// no leading dot). Union of the prose and source-code sets the editor already
/// renders. Used by the single file-open resolver so double-clicking a text
/// file in the explorer lands in the editor instead of the OS opener.
pub(crate) fn is_text_editable_ext(ext: &str) -> bool {
    let ext = ext.to_ascii_lowercase();
    TEXT_EXTENSIONS.contains(&ext.as_str()) || CODE_EXTENSIONS.contains(&ext.as_str())
}

fn detect_mode(path: &Path, is_note: bool) -> EditorMode {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let ext = ext.as_deref();
    if is_note || matches!(ext, Some("md" | "markdown")) {
        // Live Preview is the default Markdown presentation (Obsidian
        // convention); Cmd+E toggles to source mode.
        return EditorMode::Markdown { live_preview: true };
    }
    match ext {
        Some(ext) if CODE_EXTENSIONS.contains(&ext) => EditorMode::Code {
            language: ext.to_string(),
        },
        _ => EditorMode::PlainText,
    }
}

/// Split a note document into its raw frontmatter block (kept out of the
/// editable buffer), the body, and the display title. Non-note files and
/// notes without a frontmatter block pass through unchanged.
/// Continue-writing is the dominant intent for reopening a note (especially
/// one started in the Quick Note editor): land the caret at the end of the
/// document with the viewport anchored to the tail, rather than offset 0.
fn position_caret_at_end(doc: &mut Document, view: &mut ViewState) {
    doc.apply(EditorCommand::Move {
        movement: crate::editor::commands::Movement::DocEnd,
        extend: false,
    });
    view.pending_reveal = Some(crate::editor::view::Reveal::caret(doc.cursor()));
}

fn split_note(is_note: bool, raw: String) -> (Option<String>, String, String) {
    if !is_note {
        return (None, raw, String::new());
    }
    if let Some(rest) = raw.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---\n") {
            // "---\n" + header + "\n---\n", plus any blank lines between the
            // fence and the body — captures write "---\n\n" and that leading
            // blank line must not render as dead space under the title bar.
            let mut header_end = 4 + end + 5;
            while raw[header_end..].starts_with('\n') {
                header_end += 1;
            }
            let header = raw[..header_end].to_string();
            let body = raw[header_end..].to_string();
            let title = crate::notes::parse_note(&raw).0.title.unwrap_or_default();
            return (Some(header), body, title);
        }
    }
    (None, raw, String::new())
}

/// A note is empty when it has no content at all, or — for files under
/// `notes_dir` — when only capture frontmatter remains (scratch/quick notes the
/// user never typed into). Empty notes are deleted instead of saved.
/// A note holding only frontmatter is empty for lifecycle purposes (it is
/// auto-deleted on close). Applies to notes in a tier only — an arbitrary
/// Markdown file the user opened is never deleted for looking empty.
fn content_is_effectively_empty(path: &Path, content: &str) -> bool {
    // Only notes inside a tier are auto-cleaned. An empty file anywhere else
    // is the user's file (`__init__.py`, `.gitkeep`) and must survive.
    crate::notes::tier_root_for_note(path).is_some()
        && (content.is_empty() || crate::notes::parse_note(content).1.trim().is_empty())
}

/// Every `<name>.md` inside one tier, searched recursively but never across a
/// symlinked directory (a cycle would spin the UI thread forever) and never into
/// the tier's `assets/`. A tier that does not exist yet is an empty tier, not an
/// error — the first `[[link]]` must still create its target.
fn wiki_matches_in_tier(tier: &Path, name: &str) -> Result<Vec<PathBuf>, String> {
    let mut matches = Vec::new();
    let mut stack = vec![tier.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                if dir == tier {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        return Ok(matches);
                    }
                    return Err(format!("notes dir {tier:?} unreadable: {e}"));
                }
                log::warn!("notes_editor: wiki resolve skipping {dir:?}: {e}");
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                log::warn!("notes_editor: wiki resolve skipping {path:?}");
                continue;
            };
            if file_type.is_dir() {
                if entry.file_name() != "assets" {
                    stack.push(path);
                }
            } else if file_type.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("md")
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
            {
                matches.push(path);
            }
        }
    }
    Ok(matches)
}

pub(crate) fn note_path_identity(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }

    let path = normalize_lexically(path);
    let Some(parent) = path.parent() else {
        return path;
    };
    match parent.canonicalize() {
        Ok(parent) => path
            .file_name()
            .map(|name| parent.join(name))
            .unwrap_or(path),
        Err(_) => path,
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// Whether an atomic note write fsyncs before the rename.
#[derive(Clone, Copy, PartialEq)]
enum Durability {
    /// fsync the temp file before renaming — survives power loss.
    Fsync,
    /// Skip fsync — still atomic (rename), but durability is deferred.
    /// For debounced autosaves on the render thread, where an APFS fsync
    /// (1-10ms) can land exactly on the next keystroke.
    Fast,
}

/// Convert a note title into a safe lowercase filename slug (no `.md` suffix).
/// Non-alphanumeric characters become `-`; leading/trailing and consecutive
/// dashes are collapsed; falls back to `"note"` for an all-symbol title.
fn slugify_title(title: &str) -> String {
    let slug: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    // Collapse runs of dashes and trim edges.
    let slug = slug
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        "note".to_string()
    } else {
        slug
    }
}

/// Atomic save of a user document. A symlink is written through: the temp file
/// is staged beside the final target and renamed over it, so the link stays. An
/// existing file keeps its permissions.
fn write_note_atomically(path: &Path, bytes: &[u8], durability: Durability) -> std::io::Result<()> {
    let target = crate::platform::fs::symlink_target(path)?;
    if let Some(target) = &target {
        log::info!("notes_editor: saving through symlink link={path:?} target={target:?}");
    }
    let path = target.as_deref().unwrap_or(path);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let permissions = match std::fs::metadata(path) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("note");
    let temp_path = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        crate::platform::clock::now_nanos()
    ));

    let write_result = (|| {
        let mut temp_file = std::fs::File::create(&temp_path)?;
        // Before the bytes land, so a private file is never staged readable.
        if let Some(permissions) = permissions {
            temp_file.set_permissions(permissions)?;
        }
        temp_file.write_all(bytes)?;
        if durability == Durability::Fsync {
            temp_file.sync_all()?;
        }
        drop(temp_file);
        std::fs::rename(&temp_path, path)
    })();

    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }

    write_result
}

/// Header identity shared by the notes editor and a file opened from the
/// browser. `title` is the note's frontmatter title when it is non-empty;
/// `file_name` is always the on-disk name; `save_indicator` is the same
/// three-state label in both surfaces.
struct EditorChrome {
    title: Option<String>,
    file_name: String,
    save_indicator: &'static str,
    dirty: bool,
    commands_scope_badge: Option<&'static str>,
    commands_switch_label: Option<&'static str>,
}

impl TextEditorView {
    /// Shared header for notes and ordinary files. Both surfaces used to
    /// diverge: notes painted a title bar (frontmatter title, or the file
    /// stem when the title was empty) and files painted nothing. One chrome
    /// model feeds the bar and `semantic_state`.
    fn editor_chrome(&self) -> EditorChrome {
        let (file_name, commands_scope_badge) = match self.commands_scope() {
            Some(crate::cli::UserCommandScope::Workspace) => (
                format!("{} (workspace)", self.path.display()),
                Some("WORKSPACE"),
            ),
            Some(crate::cli::UserCommandScope::Global) => (
                format!(
                    "~/{}/commands.toml (global)",
                    crate::config::workspace_channel_dir()
                ),
                Some("GLOBAL"),
            ),
            None => (
                self.path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "untitled".to_string()),
                None,
            ),
        };
        let commands_switch_label =
            self.alternate_commands_target()
                .map(|(_, scope)| match scope {
                    crate::cli::UserCommandScope::Global => "Switch to global",
                    crate::cli::UserCommandScope::Workspace => "Switch to workspace",
                });
        let title = self.note_title.trim();
        let title = (self.mode.is_markdown() && !title.is_empty()).then(|| title.to_string());
        EditorChrome {
            title,
            file_name,
            save_indicator: editor_save_indicator(
                self.last_edit.is_some(),
                self.last_save_result.as_deref(),
                self.external,
            ),
            dirty: self.last_edit.is_some(),
            commands_scope_badge,
            commands_switch_label,
        }
    }
}

/// `"Save failed"` while a write error is still dirty, `"Unsaved"` while edits
/// are waiting on the debounce, `"Saved"` once the buffer matches disk.
fn editor_save_indicator(
    dirty: bool,
    last_save_result: Option<&str>,
    external: Option<ExternalChange>,
) -> &'static str {
    if external == Some(ExternalChange::Modified) {
        "Changed on disk"
    } else if external == Some(ExternalChange::Deleted) {
        "Deleted on disk"
    } else if dirty && last_save_result.is_some_and(|result| result.starts_with("error")) {
        "Save failed"
    } else if dirty {
        "Unsaved"
    } else {
        "Saved"
    }
}

/// Paint the shared editor header. Labels (not painter text) stay in the
/// accessibility tree so harness queries can see the file name and save state.
fn paint_editor_header(
    ui: &mut egui::Ui,
    colors: &crate::ui::theme::Colors,
    chrome: &EditorChrome,
) -> bool {
    let mut switched_scope = false;
    let bar_rect = egui::Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), NOTE_HEADER_BAR_HEIGHT),
    );
    ui.advance_cursor_after_rect(bar_rect);
    // The editor header is a pane header: record it for the layout report
    // the same way the terminal header does.
    let capture = crate::ui::layout_report::Capture::begin(ui.painter(), "pane_header");
    ui.painter()
        .rect_filled(bar_rect, 0.0, colors.pane_header_bg());
    let mut bar_ui = ui.new_child(egui::UiBuilder::new().max_rect(bar_rect));
    let name_color = colors.text_secondary(colors.pane_header_bg());
    let header_bg = colors.pane_header_bg();
    let save_color = match chrome.save_indicator {
        "Save failed" | "Deleted on disk" => colors.legible_on(colors.danger, header_bg),
        "Unsaved" | "Changed on disk" => colors.legible_on(colors.warning, header_bg),
        _ => colors.text_dim,
    };
    let dirty_color = colors.legible_on(colors.warning, header_bg);
    bar_ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = crate::ui::style::SPACE_SM;
        ui.add_space(crate::ui::style::SPACE_SM);
        if let Some(title) = &chrome.title {
            ui.label(
                egui::RichText::new(title)
                    .size(crate::ui::style::TEXT_HINT)
                    .color(name_color),
            );
            ui.label(
                egui::RichText::new("·")
                    .size(crate::ui::style::TEXT_HINT)
                    .color(colors.text_dim),
            );
        }
        if chrome.dirty {
            ui.label(
                egui::RichText::new("\u{25CF}")
                    .size(crate::ui::style::TEXT_HINT)
                    .color(dirty_color),
            );
        }
        if let Some(badge) = chrome.commands_scope_badge {
            ui.label(
                egui::RichText::new(badge)
                    .size(crate::ui::style::TEXT_HINT)
                    .color(colors.accent),
            );
        }
        let right_reserve = if chrome.commands_switch_label.is_some() {
            175.0
        } else {
            85.0
        };
        let max_name_w = (ui.available_width() - right_reserve).max(40.0);
        ui.allocate_ui_with_layout(
            egui::vec2(max_name_w, NOTE_HEADER_BAR_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_max_width(max_name_w);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&chrome.file_name)
                            .size(crate::ui::style::TEXT_HINT)
                            .color(name_color),
                    )
                    .truncate(),
                );
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(crate::ui::style::SPACE_SM);
            ui.label(
                egui::RichText::new(chrome.save_indicator)
                    .size(crate::ui::style::TEXT_HINT)
                    .color(save_color),
            );
            if let Some(switch_label) = chrome.commands_switch_label {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "stint 1209 migrates the editor find bar to the kit"
                )]
                let btn = ui.add(
                    egui::Button::new(
                        egui::RichText::new(switch_label)
                            .size(crate::ui::style::TEXT_HINT)
                            .color(colors.accent),
                    )
                    .frame(false),
                );
                if btn.clicked() {
                    switched_scope = true;
                }
            }
        });
    });
    ui.add_space(crate::ui::style::SPACE_XS);
    capture.finish(
        ui.painter(),
        bar_rect,
        colors.pane_header_bg(),
        vec![],
        vec![],
    );
    switched_scope
}

/// How the replace controls are laid out under the find row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplaceLayout {
    /// Replace input, `Replace` and `All` share one band.
    Inline,
    /// Input on one band, the two buttons on the next.
    Stacked,
    /// No replace controls: the pane cannot hold them without clipping or
    /// squeezing the editor. The find row is always kept.
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FindBarPlan {
    replace: ReplaceLayout,
}

impl FindBarPlan {
    fn bands(self) -> f32 {
        match self.replace {
            ReplaceLayout::Hidden => 1.0,
            ReplaceLayout::Inline => 2.0,
            ReplaceLayout::Stacked => 3.0,
        }
    }

    fn height(self) -> f32 {
        self.bands() * crate::ui::embedded_bar::BAR_TOTAL_H
    }
}

/// Measured widths of the two required replace actions (`Replace`, `All`).
fn replace_button_widths(ui: &egui::Ui) -> [f32; 2] {
    let pad = 2.0 * ui.spacing().button_padding.x;
    ["Replace", "All"].map(|label| {
        ui.fonts_mut(|fonts| {
            fonts
                .layout_no_wrap(
                    label.to_owned(),
                    egui::FontId::proportional(crate::ui::style::TEXT_CAPTION),
                    egui::Color32::WHITE,
                )
                .size()
                .x
        })
        .ceil()
            + pad
    })
}

/// Required replace actions, right to left: `All` is outermost.
fn replace_slots(widths: [f32; 2]) -> [crate::ui::bounded::Slot<'static>; 2] {
    [("all", widths[1]), ("replace", widths[0])].map(|(id, width)| crate::ui::bounded::Slot {
        id,
        width,
        compact: None,
        required: true,
    })
}

/// Chooses the replace layout through `bounded::allocate`, required actions
/// first: inline when the input keeps its minimum beside them, stacked when
/// only the buttons fit, hidden when they cannot fit at all. Whatever the
/// width allows is then dropped to `Hidden` if the editor would be left
/// shorter than `editor_min_height`.
fn plan_find_bar(
    pane_width: f32,
    available_height: f32,
    editor_min_height: f32,
    buttons: [f32; 2],
) -> FindBarPlan {
    let row = crate::ui::embedded_bar::inner_rect(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(pane_width, crate::ui::embedded_bar::BAR_TOTAL_H),
    ));
    let slots = replace_slots(buttons);
    let gap = crate::ui::style::SPACE_SM;
    // `allocate` only fails when the required actions do not fit, so the input
    // minimum is checked on the text lane it leaves.
    let inline_fits = crate::ui::bounded::allocate(row, REPLACE_INPUT_MIN_W, gap, &slots)
        .is_ok_and(|layout| layout.text.width() >= REPLACE_INPUT_MIN_W);
    let by_width = if inline_fits {
        ReplaceLayout::Inline
    } else if crate::ui::bounded::allocate(row, 0.0, gap, &slots).is_ok() {
        ReplaceLayout::Stacked
    } else {
        ReplaceLayout::Hidden
    };
    let by_width = FindBarPlan { replace: by_width };
    if available_height - by_width.height() >= editor_min_height {
        by_width
    } else {
        FindBarPlan {
            replace: ReplaceLayout::Hidden,
        }
    }
}

struct FindBarIds {
    find: egui::Id,
    replace: egui::Id,
    surface: crate::ui::focus::SurfaceKey,
}

#[derive(Default)]
struct FindBarOutput {
    query_changed: bool,
    replace_current: bool,
    replace_all: bool,
}

/// Paints the find/replace bar into `rect` (exactly `plan.height()` tall).
/// Every control is placed from rectangles allocated inside its band's safe
/// insets, so nothing is painted outside `rect`.
fn draw_find_bar(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    plan: FindBarPlan,
    bar: &mut FindBar,
    ids: FindBarIds,
    colors: &crate::ui::theme::Colors,
) -> FindBarOutput {
    use crate::ui::embedded_bar::{embedded_bottom_bar, inner_rect, BAR_TOTAL_H};
    let mut out = FindBarOutput::default();
    let gap = crate::ui::style::SPACE_SM;
    let band = |index: usize| {
        egui::Rect::from_min_size(
            rect.min + egui::vec2(0.0, index as f32 * BAR_TOTAL_H),
            egui::vec2(rect.width(), BAR_TOTAL_H),
        )
    };
    let fill = colors.pane_header_bg();

    embedded_bottom_bar(ui, band(0), fill, |ui| {
        let mut search = crate::ui::search_bar::SearchBar::with_id(ids.find, "Find\u{2026}")
            .surface(ids.surface)
            .claim_focus(std::mem::take(&mut bar.claim_focus))
            .font_size(FIND_BAR_FONT_SIZE);
        if !bar.query.is_empty() {
            search = search.position(bar.current + 1, bar.matches.len());
        }
        out.query_changed = search.show(ui, &mut bar.query, colors).changed;
    });

    if plan.replace == ReplaceLayout::Hidden {
        return out;
    }
    let widths = replace_button_widths(ui);
    let slots = replace_slots(widths);
    let replace_input = |ui: &mut egui::Ui, bar: &mut FindBar, lane: egui::Rect| {
        let mut input_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(lane)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        crate::ui::text_field::TextField::singleline(ids.replace, "Replace\u{2026}")
            .log_name("text_editor_replace")
            .show(&mut input_ui, &mut bar.replace, colors);
        // Registered under the pane so the post-frame focus reconciler keeps
        // a clicked replace field focused instead of snapping focus back to
        // the editor.
        crate::ui::focus::register_text_surface(ui.ctx(), ids.surface, ids.replace);
    };
    let buttons = |ui: &mut egui::Ui, row: &crate::ui::bounded::RowLayout, enabled: bool| {
        let (mut replace, mut all) = (false, false);
        for slot in &row.slots {
            let label = if slot.id == "replace" {
                "Replace"
            } else {
                "All"
            };
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(slot.rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            let clicked = child
                .add_enabled_ui(enabled, |ui| {
                    ui.add(
                        crate::ui::button::KitButton::new(label, colors)
                            .kind(crate::ui::button::ButtonKind::Secondary)
                            .compact()
                            .min_size(egui::vec2(
                                slot.rect.width(),
                                crate::ui::embedded_bar::BAR_CONTENT_H,
                            )),
                    )
                    .clicked()
                })
                .inner;
            if slot.id == "replace" {
                replace = clicked;
            } else {
                all = clicked;
            }
        }
        (replace, all)
    };
    let enabled = !bar.matches.is_empty();
    match plan.replace {
        ReplaceLayout::Inline => embedded_bottom_bar(ui, band(1), fill, |ui| {
            match crate::ui::bounded::allocate(
                inner_rect(band(1)),
                REPLACE_INPUT_MIN_W,
                gap,
                &slots,
            ) {
                Ok(row) => {
                    replace_input(ui, bar, row.text);
                    (out.replace_current, out.replace_all) = buttons(ui, &row, enabled);
                }
                Err(e) => {
                    log::warn!("notes_editor: planned inline replace row does not fit: {e:?}")
                }
            }
        }),
        ReplaceLayout::Stacked => {
            embedded_bottom_bar(ui, band(1), fill, |ui| {
                replace_input(ui, bar, inner_rect(band(1)));
            });
            embedded_bottom_bar(ui, band(2), fill, |ui| {
                match crate::ui::bounded::allocate(inner_rect(band(2)), 0.0, gap, &slots) {
                    Ok(row) => (out.replace_current, out.replace_all) = buttons(ui, &row, enabled),
                    Err(e) => {
                        log::warn!("notes_editor: planned stacked replace row does not fit: {e:?}")
                    }
                }
            });
        }
        ReplaceLayout::Hidden => {}
    }
    out
}

impl View for TextEditorView {
    fn sync_change_set(&mut self) -> bool {
        self.apply_change_set()
    }

    fn editor_buffer(&self) -> Option<crate::host::changes::OpenEditorBuffer> {
        Some(self.open_buffer())
    }

    fn document_load(&self) -> Option<DocumentLoad> {
        Some(match (&self.load_error, self.disk_hash) {
            (Some(error), _) => DocumentLoad::Failed(error.clone()),
            (None, Some(_)) => DocumentLoad::Loaded,
            // A missing file opens as an empty new document.
            (None, None) => DocumentLoad::New,
        })
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn type_id(&self) -> &'static str {
        "text-editor"
    }

    fn open_note_path(&self) -> Option<&Path> {
        self.is_note.then_some(self.path.as_path())
    }

    fn display_name(&self) -> String {
        if let Some(scope) = self.commands_scope() {
            return format!("commands.toml [{}]", scope.as_str());
        }
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "text-editor".to_string())
    }

    fn keyboard_capture(&self) -> bool {
        false
    }

    fn take_config_saved(&mut self) -> bool {
        std::mem::take(&mut self.config_saved)
    }

    fn show_binding_hint_for(&mut self, path: &Path, id: &'static str) {
        if self.path == path {
            self.binding_hint = Some(id);
        }
    }

    fn switch_commands_scope(&mut self) -> bool {
        self.switch_commands_scope_in_place()
    }

    fn captures_editor_shortcuts(&self) -> bool {
        !self.input_released
    }

    fn handle_key(&mut self, input: &crate::app::input_router::PlexiInput) -> KeyDisposition {
        if self.prompt.is_some() {
            return KeyDisposition::Consumed;
        }
        if input.key_pressed(egui::Key::S)
            && input
                .modifiers()
                .matches_logically(egui::Modifiers::COMMAND)
        {
            self.explicit_save();
            return KeyDisposition::Consumed;
        }
        // Cmd+Shift+G: switch commands.toml scope (workspace <-> global).
        if self.is_commands_file()
            && input.key_pressed(egui::Key::G)
            && input
                .modifiers()
                .matches_logically(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT)
        {
            self.switch_commands_scope_in_place();
            return KeyDisposition::Consumed;
        }
        // Cmd+/: toggle line comment in the editor.
        if !self.input_released
            && input.key_pressed(egui::Key::Slash)
            && input
                .modifiers()
                .matches_logically(egui::Modifiers::COMMAND)
            && self.toggle_comment()
        {
            return KeyDisposition::Consumed;
        }
        // Cmd+G: toggle Live Preview / source. (Obsidian uses Cmd+E, but the
        // host binds that to open_file_browser, and host bindings are
        // non-exact so any Cmd+E-with-extra-modifiers triggers it too.)
        if input.key_pressed(egui::Key::G)
            && input
                .modifiers()
                .matches_logically(egui::Modifiers::COMMAND)
            && self.mode.is_markdown()
        {
            self.toggle_preview_mode();
            return KeyDisposition::Consumed;
        }
        // Link commands (Markdown only). Ctrl-based: the host reserves most
        // Cmd single-letter combos (see src/host/keys.rs header).
        if self.mode.is_markdown() {
            let ctrl = input.modifiers().matches_logically(egui::Modifiers::CTRL);
            let ctrl_shift = input
                .modifiers()
                .matches_logically(egui::Modifiers::CTRL | egui::Modifiers::SHIFT);
            // Ctrl+K: create link around selection / edit link at caret.
            if input.key_pressed(egui::Key::K) && ctrl {
                self.create_or_edit_link();
                return KeyDisposition::Consumed;
            }
            // Ctrl+L / Ctrl+Shift+L: focus next / previous link.
            if input.key_pressed(egui::Key::L) && ctrl_shift {
                self.focus_visible_link(false);
                return KeyDisposition::Consumed;
            }
            if input.key_pressed(egui::Key::L) && ctrl {
                self.focus_visible_link(true);
                return KeyDisposition::Consumed;
            }
            // Ctrl+Enter: activate the link at the caret.
            if input.key_pressed(egui::Key::Enter) && ctrl {
                self.activate_link_at_caret();
                return KeyDisposition::Consumed;
            }
        }
        // Cmd+F: open find bar (or re-focus if already open).
        if input.key_pressed(egui::Key::F)
            && input
                .modifiers()
                .matches_logically(egui::Modifiers::COMMAND)
        {
            log::info!("notes_editor: Cmd+F — opening find bar");
            match &mut self.find_bar {
                Some(bar) => bar.claim_focus = true,
                None => {
                    let mut bar = FindBar::new();
                    bar.recompute(&self.doc.text());
                    self.find_bar = Some(bar);
                }
            }
            return KeyDisposition::Consumed;
        }

        if let Some(bar) = &mut self.find_bar {
            // Escape: close the find bar.
            if input.key_pressed(egui::Key::Escape) {
                log::info!("notes_editor: Escape — closing find bar");
                self.find_bar = None;
                return KeyDisposition::Consumed;
            }
            // Enter: next match. Shift+Enter: previous match.
            if input.key_pressed(egui::Key::Enter) {
                let forward = !input.modifiers().shift;
                bar.advance(forward);
                if let Some(&range) = bar.matches.get(bar.current) {
                    self.select_match(range);
                }
                return KeyDisposition::Consumed;
            }
        }

        if self.input_released {
            let enter_pressed = input.key_pressed(egui::Key::Enter) && input.modifiers().is_none();
            let i_pressed = (input.key_pressed(egui::Key::I) && input.modifiers().is_none())
                || input
                    .events()
                    .iter()
                    .any(|e| matches!(e, egui::Event::Text(s) if s == "i"));
            if enter_pressed || i_pressed {
                log::info!("text_editor: keyboard re-entered edit mode");
                self.input_released = false;
                self.reclaim_editor_focus = true;
                self.reentry_key = Some(if enter_pressed {
                    egui::Key::Enter
                } else {
                    egui::Key::I
                });
                return KeyDisposition::Consumed;
            }
        }

        // Escape with no find bar releases the body editor to pane-level
        // navigation: the pane stays open and focused, but the editor stops
        // owning the keyboard so host pane-nav keys work. egui surrenders the
        // editor's egui focus on this same Escape press (its EventFilter allows
        // escape), which flips the dispatch text-surface gate off and routes
        // the Escape here (stint 0460 delivery) rather than to the render pass.
        // Returning `Consumed` suppresses the ViewActive CloseView binding so the
        // pane is not closed. A click re-enters the editor. (An L1 declarative
        // `TextInput` is a different surface with its own Escape-to-leave-field
        // behavior; this only fires for the focused body editor.)
        if !self.input_released && input.key_pressed(egui::Key::Escape) {
            log::info!("notes_editor: Escape — releasing editor to pane-level navigation");
            self.input_released = true;
            return KeyDisposition::Consumed;
        }

        KeyDisposition::Passthrough
    }

    #[cfg(test)]
    fn font_size(&self) -> Option<f32> {
        Some(self.font_size)
    }

    fn adjust_font_size(&mut self, delta: f32) {
        self.font_size = (self.font_size + delta).clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
        log::info!("notes_editor: font_size -> {}", self.font_size);
    }

    fn reset_font_size(&mut self) {
        self.font_size = FONT_SIZE_DEFAULT;
        log::info!("notes_editor: font_size reset -> {}", self.font_size);
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &ViewRenderContext<'_>) {
        let colors = ctx.colors;
        self.host_pane_id = Some(ctx.pane_id);

        if let Some(err) = &self.load_error {
            ui.centered_and_justified(|ui| {
                ui.label(
                    egui::RichText::new(format!("Failed to open file: {err}"))
                        .size(crate::ui::style::TEXT_BODY)
                        .color(colors.danger),
                );
            });
            return;
        }

        // Fill only the remaining rect, not `max_rect()`: when this editor
        // overtakes another pane, `view_pane::render` has already allocated the
        // overtake bar above us, and filling max_rect would paint over it —
        // leaving an invisible bar-sized gap. Matches the terminal pane
        // background so note panes and terminals read as the same surface.
        ui.painter()
            .rect_filled(ui.available_rect_before_wrap(), 0.0, colors.terminal_bg);

        ui.visuals_mut().extreme_bg_color = colors.terminal_bg;
        ui.visuals_mut().override_text_color = Some(colors.text_primary);

        // One header for notes and files opened from the browser: file name
        // always, frontmatter title when a note has one, and the same save
        // indicator. The YAML block itself stays out of the buffer.
        if paint_editor_header(ui, colors, &self.editor_chrome()) {
            self.switch_commands_scope_in_place();
        }

        let te_id = egui::Id::new("text_editor_content").with(&self.path);
        // The editor is this pane's default text surface (stint 0429): the
        // post-frame reconciler grants it focus while the pane owns input.
        // While released to pane-level navigation (Escape), it deliberately
        // does NOT register — so the reconciler surrenders its focus and host
        // pane-nav keys reach `poll_actions` instead of the editor.
        if !self.input_released {
            crate::ui::focus::register_default_text_surface(
                ui.ctx(),
                crate::ui::focus::SurfaceKey::Pane(ctx.pane_id),
                te_id,
            );
        }
        if self.reclaim_editor_focus {
            self.reclaim_editor_focus = false;
            if let Some(reentry) = self.reentry_key.take() {
                let removed = ui.input_mut(|i| remove_reentry_key(&mut i.events, reentry));
                log::info!(
                    "notes_editor: discarded {removed} input events: re-entry key {reentry:?}"
                );
            }
            crate::ui::focus::claim_text_surface(
                ui.ctx(),
                crate::ui::focus::SurfaceKey::Pane(ctx.pane_id),
                te_id,
            );
        }

        // egui focus is reconciled at the end of the frame, so it can still
        // name this editor on the frame host focus has already moved away.
        // The published frame owner is current; both must agree before this
        // pane inserts text or consumes shortcuts.
        let egui_editor_focused = ui.ctx().memory(|memory| memory.has_focus(te_id));
        let owns_input =
            crate::app::input_owner::published_frame_owner_is_pane(ui.ctx(), ctx.pane_id)
                .unwrap_or(true);
        let editor_focused = egui_editor_focused && owns_input;
        let find_input_id = egui::Id::new(("text_editor_find_input", &self.path));
        let replace_input_id = egui::Id::new("text_editor_replace_input").with(&self.path);
        let find_focused = owns_input
            && self.find_bar.is_some()
            && ui.ctx().memory(|memory| {
                memory.has_focus(find_input_id) || memory.has_focus(replace_input_id)
            });
        if owns_input && !self.input_released && !editor_focused && !find_focused {
            let dropped = ui.input(|i| {
                i.events
                    .iter()
                    .filter(|e| matches!(e, egui::Event::Text(_) | egui::Event::Paste(_)))
                    .count()
            });
            if dropped > 0 {
                log::info!(
                    "notes_editor: dropped {dropped} text events: pane owns input but editor lacks egui focus"
                );
            }
        }

        // App-level shortcuts, consumed out of the frame's event queue before
        // the editor widget (which reads the same queue) can see them. Gated
        // on this pane's surfaces owning input so an unfocused notes pane
        // never steals another pane's keys.
        if editor_focused || find_focused {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)) {
                self.explicit_save();
            }
            if self.is_commands_file()
                && ui.input_mut(|i| {
                    i.consume_key(
                        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                        egui::Key::G,
                    )
                })
            {
                self.switch_commands_scope_in_place();
            }
            if editor_focused
                && !self.input_released
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Slash))
            {
                self.toggle_comment();
            }
            if self.mode.is_markdown()
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::G))
            {
                self.toggle_preview_mode();
            }
            if self.mode.is_markdown() {
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::K)) {
                    self.create_or_edit_link();
                }
                if ui.input_mut(|i| {
                    i.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::L)
                }) {
                    self.focus_visible_link(false);
                } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::L)) {
                    self.focus_visible_link(true);
                }
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::Enter)) {
                    self.activate_link_at_caret();
                }
            }
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
                log::info!("notes_editor: Cmd+F — opening find bar");
                match &mut self.find_bar {
                    Some(bar) => bar.claim_focus = true,
                    None => {
                        let mut bar = FindBar::new();
                        bar.recompute(&self.doc.text());
                        self.find_bar = Some(bar);
                    }
                }
            }
            if self.find_bar.is_some() {
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    log::info!("notes_editor: Escape — closing find bar");
                    self.find_bar = None;
                } else {
                    let back =
                        ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter));
                    let forward =
                        ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                    if back || forward {
                        if let Some(bar) = &mut self.find_bar {
                            bar.advance(forward);
                            if let Some(&range) = bar.matches.get(bar.current) {
                                self.select_match(range);
                            }
                        }
                    }
                }
            }
        }

        if let Some(id) = self.binding_hint.filter(|_| self.is_config_file()) {
            crate::ui::typography::caption(
                ui,
                format!("Set {id} under [keybindings] to the chord you want."),
                colors,
            );
        }
        self.show_save_error_banner(ui, colors);
        self.show_commands_diagnostics_banner(ui, colors);
        self.show_change_banner(ui, colors);

        // When the find bar is open, plan its bands from the pane's width and
        // height first and reserve exactly that at the bottom, so neither the
        // bar nor the editor is ever painted past the pane edge.
        let find_plan = self.find_bar.is_some().then(|| {
            plan_find_bar(
                ui.available_width(),
                ui.available_height(),
                FIND_EDITOR_MIN_LINES * self.view.line_height,
                replace_button_widths(ui),
            )
        });
        let editor_height =
            (ui.available_height() - find_plan.map_or(0.0, FindBarPlan::height)).max(0.0);
        let editor_rect = egui::Rect::from_min_size(
            ui.cursor().min,
            egui::vec2(ui.available_width(), editor_height),
        );

        let (highlights, current_highlight) = match &self.find_bar {
            Some(bar) => (bar.matches.clone(), Some(bar.current)),
            None => (Vec::new(), None),
        };
        let revision_before = self.doc.revision();
        // Same 4px horizontal text inset the old TextEdit margin provided.
        let mut editor_ui = ui
            .new_child(egui::UiBuilder::new().max_rect(editor_rect.shrink2(egui::vec2(4.0, 0.0))));
        editor_ui.visuals_mut().override_text_color = Some(colors.text_primary);
        editor_ui.visuals_mut().selection.stroke.color = colors.accent;
        let mut widget = EditorWidget::new(&mut self.doc, &mut self.view)
            .id(te_id)
            // A find bar claiming focus this frame (Cmd+F) owns its keys (stint 2136).
            .active(
                editor_focused
                    && !self.input_released
                    && !self.find_bar.as_ref().is_some_and(|bar| bar.claim_focus),
            )
            .font_size(self.font_size)
            .mode(self.mode.clone())
            .highlights(
                highlights,
                current_highlight,
                colors.warning.gamma_multiply(0.45),
                colors.accent.gamma_multiply(0.55),
            );
        if self.mode.is_code() {
            // Syntect styles map onto host design tokens — never a syntect
            // theme's raw colors.
            let token = |kind| crate::ui::syntax::token_color(kind, colors, colors.terminal_bg);
            widget = widget.code_theme(CodeTheme {
                gutter_text: colors.text_dim,
                current_line_bg: colors.bg_hover.gamma_multiply(0.55),
                keyword: token(TokenKind::Keyword),
                string: token(TokenKind::String),
                comment: token(TokenKind::Comment),
                number: token(TokenKind::Number),
                ty: token(TokenKind::Type),
                function: token(TokenKind::Function),
                punctuation: token(TokenKind::Punctuation),
            });
            if let Some(highlighter) = &mut self.highlighter {
                widget = widget.span_provider(highlighter);
            }
        }
        if self.mode.is_markdown() {
            // Live Preview styles map onto host design tokens; styling only
            // changes color/underline within lines — inline image strips add
            // per-line extra height through the shared view layout
            // (see src/editor/preview.rs and src/editor/view.rs).
            widget = widget.markdown_theme(MarkdownTheme {
                marker: colors.text_dim,
                heading: colors.accent,
                strong: colors.warning,
                emphasis: colors.text_primary,
                code: colors.success,
                quote: colors.text_section,
                rule: colors.text_dim,
                link: colors.accent,
            });
            // Cache attached in both presentations: source mode still needs
            // link spans for modifier-click activation.
            if let Some(cache) = &mut self.md_cache {
                widget = widget.markdown_preview(cache);
            }
            if self.mode.is_live_preview() {
                let base = self
                    .path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf();
                widget = widget.images(&mut self.image_cache, base);
            }
        }
        let output = widget.show(&mut editor_ui);
        let response = output.response;
        ui.advance_cursor_after_rect(editor_rect);

        if let Some(link) = output.link_activation {
            self.activate_link(&link);
        }

        // Clicking the editor re-enters it: clears any Escape release and, when
        // the find input (or nothing) holds focus, claims the editor surface
        // back (the reconciler grants it post-frame). The claim must register
        // this frame, so re-register the default surface too if it was skipped
        // above while released.
        if response.clicked() {
            if self.input_released {
                log::info!("notes_editor: click — re-entering editor from pane-level navigation");
                self.input_released = false;
                crate::ui::focus::register_default_text_surface(
                    ui.ctx(),
                    crate::ui::focus::SurfaceKey::Pane(ctx.pane_id),
                    te_id,
                );
            }
            if !editor_focused {
                crate::ui::focus::claim_text_surface(
                    ui.ctx(),
                    crate::ui::focus::SurfaceKey::Pane(ctx.pane_id),
                    te_id,
                );
            }
        }

        if self.doc.revision() != revision_before {
            self.last_edit = Some(Instant::now());
            let text = self.doc.text();
            if let Some(bar) = &mut self.find_bar {
                bar.recompute(&text);
            }
        }

        if editor_focused != self.editor_focused {
            log::info!(
                "notes_editor: focus transition focused={editor_focused} \
                 egui_focused={egui_editor_focused} owns_input={owns_input}"
            );
            self.editor_focused = editor_focused;
        }

        self.maybe_autosave();

        if let (Some(bar), Some(plan)) = (&mut self.find_bar, find_plan) {
            if bar.layout != Some(plan.replace) {
                log::info!(
                    "notes_editor: find bar layout replace={:?} width={:.0} bands={}",
                    plan.replace,
                    editor_rect.width(),
                    plan.height() / crate::ui::embedded_bar::BAR_TOTAL_H
                );
                bar.layout = Some(plan.replace);
            }
            let bars_rect = egui::Rect::from_min_size(
                egui::pos2(editor_rect.left(), editor_rect.bottom()),
                egui::vec2(editor_rect.width(), plan.height()),
            );
            ui.advance_cursor_after_rect(bars_rect);
            let out = draw_find_bar(
                ui,
                bars_rect,
                plan,
                bar,
                FindBarIds {
                    find: find_input_id,
                    replace: replace_input_id,
                    surface: crate::ui::focus::SurfaceKey::Pane(ctx.pane_id),
                },
                colors,
            );
            if out.query_changed {
                bar.recompute(&self.doc.text());
                log::info!(
                    "notes_editor: find query changed — {} matches",
                    bar.matches.len()
                );
            }
            if out.replace_current {
                self.replace_current();
            }
            if out.replace_all {
                self.replace_all();
            }
        }
    }

    fn wants_close(&self) -> bool {
        self.wants_close
    }

    fn request_close(&mut self) -> bool {
        self.request_leave(CloseIntent::Pane)
    }

    fn request_quit(&mut self) -> bool {
        self.request_leave(CloseIntent::Quit)
    }

    fn unsaved_changes_dialog(&self) -> Option<UnsavedChangesDialog> {
        self.prompt.map(|prompt| UnsavedChangesDialog {
            path: self.path.display().to_string(),
            conflicted: matches!(
                prompt,
                Prompt::Overwrite
                    | Prompt::Close {
                        conflicted: true,
                        ..
                    }
                    | Prompt::Switch { conflicted: true }
            ),
            reload: prompt == Prompt::Overwrite,
            error: self
                .last_save_result
                .as_ref()
                .filter(|result| result.starts_with("error:"))
                .cloned(),
        })
    }

    fn resolve_unsaved_changes(&mut self, choice: UnsavedChangesChoice) {
        self.apply_prompt_choice(choice);
    }

    fn service_external(
        &mut self,
        wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
    ) -> bool {
        if self.load_error.is_some() {
            return false;
        }
        let armed_for_path = self.watch.as_ref().map(|(path, _)| path == &self.path);
        if armed_for_path != Some(true) {
            self.watch = None;
            // Writes land in a symlink's target, so that is the file to watch.
            let watched = match crate::platform::fs::symlink_target(&self.path) {
                Ok(target) => target.unwrap_or_else(|| self.path.clone()),
                // Dangling: nothing to watch until the link itself changes.
                Err(_) => self.path.clone(),
            };
            let (Some(parent), Some(name)) = (watched.parent(), watched.file_name()) else {
                return false;
            };
            if !parent.is_dir() {
                return false;
            }
            match crate::host::path_watch::PathWatch::new(
                parent,
                Some(name.to_os_string()),
                std::sync::Arc::clone(wake),
                "editor_file",
            ) {
                Ok(watch) => {
                    self.watch = Some((self.path.clone(), watch));
                    // Anything that landed between load and arm.
                    return self.check_disk();
                }
                Err(e) => {
                    log::warn!("notes_editor: cannot watch {:?}: {e}", self.path);
                    return false;
                }
            }
        }
        match &self.watch {
            Some((_, watch)) if watch.take_changed() => self.check_disk(),
            _ => false,
        }
    }

    fn take_pending_commands(&mut self) -> Vec<ViewCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    fn serialize_state(&self) -> Option<serde_json::Value> {
        let mut state = serde_json::json!({
            "path": self.path.to_string_lossy(),
            "font_size": self.font_size,
        });
        if let Some(position) = self.current_position() {
            match serde_json::to_value(position) {
                Ok(value) => state["position"] = value,
                Err(e) => log::warn!(
                    "text_editor: cannot save position for {:?} in pane state: {e}",
                    self.path
                ),
            }
        }
        Some(state)
    }

    fn restore_state(&mut self, state: &serde_json::Value) {
        if let Some(size) = state.get("font_size").and_then(|v| v.as_f64()) {
            self.font_size = (size as f32).clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
            log::info!("notes_editor: font_size restored -> {}", self.font_size);
        }
        if let Some(p) = state.get("path").and_then(|v| v.as_str()) {
            let new_path = PathBuf::from(p);
            if note_path_identity(&new_path) != note_path_identity(&self.path) {
                log::info!(
                    "notes_editor: switching from {:?} to {:?}",
                    self.path,
                    new_path
                );
                if self.is_note && self.last_edit.is_some() {
                    self.flush();
                }
                if self.last_edit.is_some() {
                    self.pending_switch = Some(state.clone());
                    self.open_prompt(Prompt::Switch {
                        conflicted: self.external == Some(ExternalChange::Modified),
                    });
                    return;
                }
                self.remember_position();
                let (raw, load_error) = match std::fs::read_to_string(&new_path) {
                    Ok(s) => (s, None),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), None),
                    Err(e) => (String::new(), Some(e.to_string())),
                };
                self.is_note = crate::notes::tier_root_for_note(&new_path).is_some();
                self.disk_hash =
                    (load_error.is_none() && new_path.exists()).then(|| fnv1a64(raw.as_bytes()));
                self.external = None;
                self.prompt = None;
                self.mode = detect_mode(&new_path, self.is_note);
                let (note_header, content, note_title) = split_note(self.mode.is_markdown(), raw);
                log::info!(
                    "notes_editor: mode selected {} for {:?}",
                    self.mode.describe(),
                    new_path
                );
                self.highlighter = self.mode.language().and_then(SyntaxHighlighter::new);
                self.md_cache = self.mode.is_markdown().then(MarkdownLayoutCache::default);
                self.path = new_path;
                self.doc = Document::new(&content);
                self.view = ViewState::default();
                if self.is_note {
                    position_caret_at_end(&mut self.doc, &mut self.view);
                }
                self.note_header = note_header;
                self.note_title = note_title;
                self.load_error = load_error;
                self.last_edit = None;
                self.find_bar = None;
                self.refresh_commands_diagnostics();
                self.restore_remembered_position();
            }
            self.restore_pane_position(state);
        }
    }

    fn rename_seed(&self) -> Option<String> {
        self.is_note.then(|| self.note_title.clone())
    }

    fn on_pane_renamed(&mut self, name: &str) {
        self.apply_note_title(name);
    }

    fn semantic_state(&self) -> Option<serde_json::Value> {
        let sem = self.doc.semantic_state(self.view.scroll_y);
        let buffer = self.doc.buffer();
        let anchor_char = movement::cursor_to_char(buffer, sem.selection.anchor);
        let caret_char = movement::cursor_to_char(buffer, sem.cursor);
        let cursor = movement::clamp(buffer, sem.cursor);
        let line_count = buffer.line_count();
        // Markdown mode reports the caret's parsed block (Live Preview
        // granularity); other modes fall back to the caret's source line.
        let (block_start_line, block_end_line, block_kind) = if self.mode.is_markdown() {
            let layout = preview::parse_markdown_layout(&sem.text);
            match layout.block_at_line(cursor.line) {
                Some(block) => (
                    block.lines.start,
                    block.lines.end,
                    format!("{:?}", block.kind),
                ),
                None => (cursor.line, cursor.line + 1, "Blank".to_string()),
            }
        } else {
            (cursor.line, cursor.line + 1, "SourceLine".to_string())
        };
        let line_start_char = buffer.line_to_char(block_start_line.min(line_count - 1));
        let block_end_char = if block_end_line < line_count {
            buffer.line_to_char(block_end_line)
        } else {
            buffer.len()
        };
        let active = buffer
            .slice(line_start_char, block_end_char)
            .trim_end_matches('\n')
            .to_string();
        // Report the range that slices back to exactly `active`: the trailing
        // block-separator newline(s) trimmed above are excluded from `end`.
        let line_end_char = line_start_char + active.chars().count();
        let visible = self.view.visible_lines(line_count);
        let visible_start = if visible.start < line_count {
            buffer.line_to_char(visible.start)
        } else {
            buffer.len()
        };
        let visible_end = if visible.end < line_count {
            buffer.line_to_char(visible.end)
        } else {
            buffer.len()
        };
        let visible_source = buffer.slice(visible_start, visible_end);
        let link_details = preview::link_targets(&visible_source);
        let image_details = preview::image_spans(&visible_source);
        let links: Vec<String> = link_details.iter().map(|l| l.dest.clone()).collect();
        let images: Vec<String> = image_details.iter().map(|i| i.dest.clone()).collect();
        let visible_links: Vec<serde_json::Value> = link_details
            .iter()
            .map(|l| {
                serde_json::json!({
                    "kind": match l.kind {
                        LinkKind::Markdown => "markdown",
                        LinkKind::Autolink => "autolink",
                        LinkKind::BareUrl => "bare_url",
                        LinkKind::Wiki => "wiki",
                    },
                    "target": l.dest,
                    "display": l.display,
                    "start": l.bytes.start,
                    "end": l.bytes.end,
                })
            })
            .collect();
        let visible_image_details: Vec<serde_json::Value> = image_details
            .iter()
            .map(|i| {
                serde_json::json!({
                    "target": i.dest,
                    "alt": i.alt,
                    "start": i.bytes.start,
                    "end": i.bytes.end,
                })
            })
            .collect();
        let chrome = self.editor_chrome();
        Some(serde_json::json!({
            "kind": "notes_editor",
            "source_text": sem.text,
            "primary_selection": {"anchor": anchor_char, "caret": caret_char},
            "caret": caret_char,
            "scroll": {"y": sem.scroll_y},
            "dirty": self.last_edit.is_some(),
            "external_change": self.external.map(|e| format!("{e:?}")),
            "prompt": self.prompt.map(|p| format!("{p:?}")),
            "last_save_result": self.last_save_result,
            "file_name": chrome.file_name,
            "header_title": chrome.title,
            "save_indicator": chrome.save_indicator,
            "commands_scope": self.commands_scope().map(|s| s.as_str()),
            "commands_diagnostics": self.commands_diagnostics,
            "active_markdown_block": {
                "start": line_start_char,
                "end": line_end_char,
                "source": active,
                "kind": block_kind,
                "granularity": if self.mode.is_markdown() { "block" } else { "source_line" },
            },
            "editor_mode": self.mode.describe(),
            "preview_mode": match &self.mode {
                EditorMode::Markdown { live_preview: true } => Some("live_preview"),
                EditorMode::Markdown { live_preview: false } => Some("source"),
                _ => None,
            },
            "visible_link_targets": links,
            "visible_links": visible_links,
            "visible_images": images,
            "visible_image_details": visible_image_details,
            "last_link_activation": self.last_link_activation,
            "undo_available": sem.can_undo,
            "redo_available": sem.can_redo,
            "focused": self.editor_focused,
            "input_released": self.input_released,
            "last_drop_result": self.last_drop_result,
            "path": self.path,
            "change_set": self.change_view.as_ref().map(|view| {
                serde_json::json!({
                    "id": view.id,
                    "status": view.status,
                    "diff": view.diff,
                    "conflict": view.conflict,
                })
            }),
        }))
    }

    fn drop_file(&mut self, path_or_url: &str) -> Result<serde_json::Value, String> {
        let source_kind = if path_or_url.contains("://") {
            "url"
        } else {
            "file"
        };
        let result = self.ingest_drop(path_or_url, source_kind);
        match &result {
            Ok(accepted) => {
                log::info!(
                    "notes_editor: drop ingest source_kind={source_kind} outcome=accepted \
                     detail={accepted}"
                );
                self.last_drop_result = Some(accepted.clone());
            }
            Err(reason) => {
                log::info!(
                    "notes_editor: drop ingest source_kind={source_kind} outcome=rejected \
                     reason={reason}"
                );
                self.last_drop_result = Some(serde_json::json!({
                    "result": "rejected",
                    "source_kind": source_kind,
                    "reason": reason,
                }));
            }
        }
        result
    }
}

/// Stable 64-bit FNV-1a content hash: deterministic across builds/releases,
/// so asset names derived from it stay stable forever.
/// Remove the key press that re-entered edit mode and, for `i`, the text it
/// typed. Returns how many events were removed.
fn remove_reentry_key(events: &mut Vec<egui::Event>, reentry: egui::Key) -> usize {
    let before = events.len();
    let press = events
        .iter()
        .position(|e| matches!(e, egui::Event::Key { key, pressed: true, .. } if *key == reentry));
    if let Some(index) = press {
        events.remove(index);
    }
    if reentry == egui::Key::I {
        if let Some(index) = events
            .iter()
            .position(|e| matches!(e, egui::Event::Text(t) if t == "i"))
        {
            events.remove(index);
        }
    }
    before - events.len()
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Lexical relative path from `from_dir` to `target` (both absolute,
/// lexically normalized), as a `/`-separated Markdown-ready string.
fn relative_reference(from_dir: &Path, target: &Path) -> String {
    let target = normalize_lexically(target);
    let from: Vec<_> = from_dir.components().collect();
    let to: Vec<_> = target.components().collect();
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<String> = vec!["..".to_string(); from.len() - common];
    parts.extend(
        to[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}

/// A safe lowercase asset-name stem from the dropped file's name.
fn asset_stem(source: &Path) -> String {
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let slug = slugify_title(stem);
    if slug == "note" && !stem.eq_ignore_ascii_case("note") {
        "image".to_string()
    } else {
        slug
    }
}

impl TextEditorView {
    /// 0478 drop ingest: local decodable images copy into
    /// `<note-parent>/assets/` under a content-hash stable name and insert a
    /// relative reference; http(s) image URLs insert a remote reference
    /// without downloading. Every rejection returns a reason without
    /// mutating the note.
    fn ingest_drop(
        &mut self,
        path_or_url: &str,
        source_kind: &str,
    ) -> Result<serde_json::Value, String> {
        if !self.mode.is_markdown() {
            return Err("image drops are only supported in Markdown documents".to_string());
        }
        if source_kind == "url" {
            let url = url::Url::parse(path_or_url)
                .map_err(|e| format!("invalid URL {path_or_url:?}: {e}"))?;
            if let Ok(path) = url.to_file_path() {
                return self.ingest_local_image(&path);
            }
            if !matches!(url.scheme(), "http" | "https") {
                return Err(format!("unsupported URL scheme {:?}", url.scheme()));
            }
            let markdown = format!("![]({path_or_url})");
            self.insert_isolated(markdown.clone());
            return Ok(serde_json::json!({
                "result": "accepted",
                "source_kind": "url",
                "markdown": markdown,
            }));
        }
        self.ingest_local_image(Path::new(path_or_url))
    }

    fn ingest_local_image(&mut self, source: &Path) -> Result<serde_json::Value, String> {
        let bytes = std::fs::read(source)
            .map_err(|e| format!("failed to read dropped file {}: {e}", source.display()))?;
        // Validate by decoding the content — never by extension.
        image::load_from_memory(&bytes)
            .map_err(|e| format!("not a decodable image ({}): {e}", source.display()))?;
        let format = image::guess_format(&bytes)
            .map_err(|e| format!("unrecognized image container ({}): {e}", source.display()))?;
        let ext = format.extensions_str().first().copied().unwrap_or("img");

        let parent = self
            .path
            .parent()
            .ok_or_else(|| format!("note {} has no parent directory", self.path.display()))?;
        // Attachments live in an `assets/` directory beside the note. A tier is
        // flat, so this is the tier's own `assets/` for a note in one and a
        // sibling directory for arbitrary Markdown — one rule, no special case,
        // and a context tier's attachments stay inside the context root where
        // they move with the project.
        let assets_dir = parent.join("assets");
        std::fs::create_dir_all(&assets_dir)
            .map_err(|e| format!("failed to create {}: {e}", assets_dir.display()))?;

        let hash = fnv1a64(&bytes);
        let stem = asset_stem(source);
        let mut name = format!("{stem}-{hash:016x}.{ext}");
        let mut deduped = false;
        let mut counter = 2usize;
        loop {
            let candidate = assets_dir.join(&name);
            if !candidate.exists() {
                std::fs::write(&candidate, &bytes)
                    .map_err(|e| format!("failed to save {}: {e}", candidate.display()))?;
                break;
            }
            match std::fs::read(&candidate) {
                Ok(existing) if existing == bytes => {
                    deduped = true; // identical content already stored
                    break;
                }
                Ok(_) => {
                    name = format!("{stem}-{hash:016x}-{counter}.{ext}");
                    counter += 1;
                }
                Err(e) => {
                    return Err(format!(
                        "failed to inspect existing asset {}: {e}",
                        candidate.display()
                    ));
                }
            }
        }

        // Reference relative to the note's own directory so standard
        // Markdown resolution finds the asset (`assets/…` next to the file,
        // `../assets/…` from a collection subfolder).
        let reference = relative_reference(&normalize_lexically(parent), &assets_dir.join(&name));
        let markdown = format!("![]({reference})");
        self.insert_isolated(markdown.clone());
        log::info!(
            "notes_editor: drop saved asset {reference} ({} bytes, hash={hash:016x}, deduped={deduped})",
            bytes.len()
        );
        Ok(serde_json::json!({
            "result": "accepted",
            "source_kind": "file",
            "asset": reference,
            "markdown": markdown,
            "deduped": deduped,
        }))
    }
}

impl Drop for TextEditorView {
    fn drop(&mut self) {
        // Save unsaved edits; also clean up empty notes (flush deletes them).
        if self.last_edit.is_some() || (self.load_error.is_none() && self.is_effectively_empty()) {
            self.flush();
        }
        // Unprompted close paths (CLI, quit) save a dirty file like they always
        // did; `flush_with` refuses when that would clobber an external write.
        self.remember_position();
    }
}

impl super::PlexiApp {
    /// Load and save the editor position store off the UI thread (stint
    /// 1236). Runs from `App::logic`, so an occluded host still persists.
    pub(super) fn service_editor_positions(&mut self) {
        let notices = crate::host::editor_positions::service(&self.ui_wake);
        self.post_editor_position_notices(notices);
    }

    /// Blocking final write of unsaved editor positions. Quit paths only.
    pub(crate) fn flush_editor_positions_now(&mut self) {
        let notices = crate::host::editor_positions::flush_now();
        self.post_editor_position_notices(notices);
    }

    fn post_editor_position_notices(
        &mut self,
        notices: Vec<crate::host::editor_positions::Notice>,
    ) {
        for notice in notices {
            log::info!("editor_positions: notice posted title={:?}", notice.title);
            self.enqueue_notification(
                crate::app::notifications::NotifySource::HostInternal,
                crate::app::notifications::PendingNotification {
                    notify_id: crate::app::notifications::new_notify_id("editor-positions"),
                    title: notice.title.to_string(),
                    body: notice.body,
                    scope: plexi_protocol::NotifyScope::Global,
                    ..Default::default()
                },
            );
        }
    }

    /// Arm and drain plugin file watchers even when no experiment is enabled.
    pub(super) fn service_pane_external_io(&mut self) -> bool {
        let started = std::time::Instant::now();
        let mut changed = false;
        for window in &mut self.windows {
            let root = self
                .router
                .iter()
                .find(|context| context.context_id == window.context_id)
                .map(|context| context.root.as_path());
            let mode = self.assistant_tool_modes.get(&window.context_id).copied();
            for pane in window.panes.values_mut() {
                if let Some(app) = pane.as_view_mut() {
                    app.runtime.show_context_root(root);
                    app.runtime.show_assistant_tool_mode(mode);
                    changed |= app.runtime.service_external(&self.ui_wake);
                }
            }
        }
        let elapsed = started.elapsed();
        if elapsed.as_millis() >= 50 {
            log::warn!(
                "pane_external_io: servicing blocked the UI thread for {}ms",
                elapsed.as_millis()
            );
        }
        changed
    }

    /// Show change-set previews on open text editors and publish their buffers
    /// so a later accept can refuse an unsaved conflict.
    pub(super) fn sync_editor_change_sets(&mut self) -> bool {
        if !crate::release::feature_enabled(crate::release::ReleaseFeature::ChangeSets) {
            return false;
        }
        let started = std::time::Instant::now();
        let mut changed = false;
        let mut buffers = Vec::new();
        for window in &mut self.windows {
            for pane in window.panes.values_mut() {
                let Some(app) = pane.as_view_mut() else {
                    continue;
                };
                changed |= app.runtime.sync_change_set();
                if let Some(buffer) = app.runtime.editor_buffer() {
                    buffers.push(buffer);
                }
            }
        }
        crate::host::changes::publish_editor_buffers(&buffers);
        let elapsed = started.elapsed();
        if elapsed.as_millis() >= 50 {
            log::warn!(
                "changes: editor sync blocked the UI thread for {}ms",
                elapsed.as_millis()
            );
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::view_trait::View;
    use crate::editor::Cursor;

    fn isolated_editor(
        body: &str,
    ) -> (
        tempfile::TempDir,
        crate::config::TestProfileDirGuard,
        PathBuf,
        TextEditorView,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let guard = crate::config::set_test_profile_dir(profile);
        let file = dir.path().join("draft.txt");
        std::fs::write(&file, body).unwrap();
        let app = TextEditorView::new(file.clone());
        (dir, guard, file, app)
    }

    #[test]
    fn pending_change_previews_in_the_editor_and_accept_revert_update_the_buffer() {
        let (_dir, _guard, file, mut app) = isolated_editor("alpha\n");
        crate::host::changes::allow_edit("editor-bot", &file, "alpha", "beta").unwrap();
        let prepared =
            crate::host::changes::propose_gated("editor-bot", &file, "alpha", "beta").unwrap();
        app.sync_change_set();
        let state = app.semantic_state().expect("editor state");
        assert_eq!(state["source_text"], "alpha\n");
        assert_eq!(state["dirty"], false);
        assert_eq!(state["change_set"]["status"], "pending");
        let diff = state["change_set"]["diff"].as_str().unwrap();
        assert!(diff.contains("-alpha\n"), "{diff}");
        assert!(diff.contains("+beta\n"), "{diff}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "alpha\n");

        app.accept_visible_change();
        let accepted = app.semantic_state().unwrap();
        assert_eq!(accepted["source_text"], "beta\n");
        assert!(accepted["change_set"].is_null());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "beta\n");

        crate::host::changes::revert_gated(&prepared.id).unwrap();
        app.sync_change_set();
        assert_eq!(app.semantic_state().unwrap()["source_text"], "alpha\n");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "alpha\n");
    }

    #[test]
    fn disk_change_shows_stale_and_unsaved_buffer_is_not_overwritten() {
        let (_dir, _guard, file, mut app) = isolated_editor("alpha\n");
        crate::host::changes::allow_edit("editor-bot", &file, "alpha", "beta").unwrap();
        let prepared =
            crate::host::changes::propose_gated("editor-bot", &file, "alpha", "beta").unwrap();
        std::fs::write(&file, "alpha\nextra\n").unwrap();
        app.sync_change_set();
        let state = app.semantic_state().unwrap();
        assert_eq!(state["source_text"], "alpha\n");
        assert_eq!(state["change_set"]["status"], "stale");
        let refused = crate::host::changes::accept_gated(&prepared.id).unwrap_err();
        let crate::host::changes::GateStop::Failed(message) = refused else {
            panic!("expected stale");
        };
        assert!(message.starts_with("stale:"), "{message}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "alpha\nextra\n");
        assert_eq!(app.semantic_state().unwrap()["source_text"], "alpha\n");

        app.test_set_unsaved("alpha!\n");
        let file2 = file.clone();
        std::fs::write(&file2, "alpha\n").unwrap();
        crate::host::changes::allow_edit("editor-bot", &file2, "alpha", "beta").unwrap();
        let second =
            crate::host::changes::propose_gated("editor-bot", &file2, "alpha", "beta").unwrap();
        app.sync_change_set();
        crate::host::changes::publish_editor_buffers(&[app.open_buffer()]);
        let unsaved = app.semantic_state().unwrap();
        assert_eq!(unsaved["source_text"], "alpha!\n");
        assert_eq!(unsaved["change_set"]["status"], "stale");
        assert_eq!(unsaved["change_set"]["conflict"], "unsaved");
        let refused = crate::host::changes::accept_gated(&second.id).unwrap_err();
        let crate::host::changes::GateStop::Failed(message) = refused else {
            panic!("expected stale");
        };
        assert!(message.starts_with("stale:"), "{message}");
        assert_eq!(app.semantic_state().unwrap()["source_text"], "alpha!\n");
        assert_eq!(std::fs::read_to_string(&file2).unwrap(), "alpha\n");
    }

    fn unique_temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{name}-{}-{}", std::process::id(), unique_suffix()))
    }

    fn unique_suffix() -> u128 {
        crate::platform::clock::now_nanos()
    }

    #[test]
    fn frontmatter_only_note_counts_as_empty_inside_a_tier() {
        let tier = PathBuf::from("/fake-project/.plexi/notes");
        let note = tier.join("note-1.md");
        let nested = tier.join("project").join("idea.md");
        let outside = PathBuf::from("/projects/readme.md");
        let frontmatter_only = "---\ntitle: \"\"\nsource: \"scratchpad\"\n---\n\n";
        let with_body = "---\nsource: \"scratchpad\"\n---\nactual content\n";

        // Frontmatter-only is empty only for notes inside a tier — an arbitrary
        // Markdown file the user opened is never auto-deleted for looking empty.
        assert!(content_is_effectively_empty(&note, frontmatter_only));
        assert!(
            content_is_effectively_empty(&nested, frontmatter_only),
            "a wiki subdirectory is still inside the tier"
        );
        assert!(!content_is_effectively_empty(&outside, frontmatter_only));

        // A real body is never empty; zero bytes always is.
        assert!(!content_is_effectively_empty(&note, with_body));
        assert!(content_is_effectively_empty(&note, ""));
        assert!(
            !content_is_effectively_empty(&outside, ""),
            "an empty file outside the notes tiers is a real file, not litter"
        );
    }

    #[test]
    fn closing_an_existing_empty_file_outside_the_tiers_keeps_it() {
        let dir = unique_temp_dir("editor-empty-file-kept");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("__init__.py");
        std::fs::write(&path, "").unwrap();
        let app = TextEditorView::new(path.clone());
        drop(app);
        assert!(
            path.exists(),
            "opening and closing must not delete the file"
        );

        let mut app = TextEditorView::new(path.clone());
        app.doc.apply(EditorCommand::InsertText("x".into()));
        app.doc.apply(EditorCommand::Undo);
        app.last_edit = Some(Instant::now());
        app.flush();
        assert!(path.exists(), "saving an emptied file writes it empty");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_note_inside_a_tier_is_still_cleaned_up() {
        let dir = unique_temp_dir("editor-empty-note-cleaned");
        let tier = dir.join(".plexi").join("notes");
        std::fs::create_dir_all(&tier).unwrap();
        let path = tier.join("scratch.md");
        std::fs::write(&path, "---\nsource: \"scratchpad\"\n---\n\n").unwrap();
        let app = TextEditorView::new(path.clone());
        drop(app);
        assert!(!path.exists(), "an empty tier note is deleted on close");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn semantic_active_block_handles_unicode_caret_positions() {
        let dir = unique_temp_dir("notes-semantic-unicode");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("unicode.md");
        std::fs::write(&path, "😀 café\nsecond").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        app.doc.apply(EditorCommand::SetCursor(Cursor::new(0, 6)));
        let state = crate::app::view_trait::View::semantic_state(&app).unwrap();
        // Markdown block granularity: the two lines are one paragraph block.
        assert_eq!(state["active_markdown_block"]["source"], "😀 café\nsecond");
        assert_eq!(state["active_markdown_block"]["kind"], "Paragraph");
        assert_eq!(state["caret"], 6);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn semantic_state_reports_multiline_selection_as_char_offsets() {
        let dir = unique_temp_dir("notes-semantic-multiline");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("multi.md");
        std::fs::write(&path, "one\ntwo\nthree").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        app.doc.apply(EditorCommand::SetCursor(Cursor::new(0, 2)));
        app.doc.apply(EditorCommand::ExtendTo(Cursor::new(2, 3)));
        let state = crate::app::view_trait::View::semantic_state(&app).unwrap();
        assert_eq!(state["primary_selection"]["anchor"], 2);
        assert_eq!(state["primary_selection"]["caret"], 11);
        assert_eq!(app.doc.selected_text(), "e\ntwo\nthr");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn editor_chrome_shows_the_file_name_and_the_same_save_indicator() {
        let dir = unique_temp_dir("editor-chrome");
        std::fs::create_dir_all(&dir).unwrap();

        let note_path = dir.join("note-20261008-175654.md");
        std::fs::write(
            &note_path,
            "---\ntitle: \"\"\nsource: \"quick-note\"\n---\n\nand now?\n",
        )
        .unwrap();
        let quick = TextEditorView::new_for_test_note(note_path);
        let quick_chrome = quick.editor_chrome();
        assert_eq!(quick_chrome.file_name, "note-20261008-175654.md");
        assert_eq!(
            quick_chrome.title, None,
            "an empty frontmatter title is not a header title"
        );
        assert_eq!(quick_chrome.save_indicator, "Saved");

        let titled_path = dir.join("groceries.md");
        std::fs::write(
            &titled_path,
            "---\ntitle: \"Groceries\"\nsource: \"scratchpad\"\n---\nmilk\n",
        )
        .unwrap();
        let titled = TextEditorView::new_for_test_note(titled_path);
        let titled_chrome = titled.editor_chrome();
        assert_eq!(titled_chrome.file_name, "groceries.md");
        assert_eq!(titled_chrome.title.as_deref(), Some("Groceries"));
        assert_eq!(titled_chrome.save_indicator, "Saved");

        let file_path = dir.join("temp.md");
        std::fs::write(&file_path, "# hello\n").unwrap();
        let mut file = TextEditorView::new(file_path);
        let file_chrome = file.editor_chrome();
        assert!(!file.is_note, "a file outside a notes tier is not a note");
        assert_eq!(file_chrome.file_name, "temp.md");
        assert_eq!(file_chrome.title, None);
        assert_eq!(file_chrome.save_indicator, "Saved");

        file.last_edit = Some(Instant::now());
        assert_eq!(file.editor_chrome().save_indicator, "Unsaved");
        file.last_save_result = Some("error: disk full".to_string());
        assert_eq!(file.editor_chrome().save_indicator, "Save failed");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_note_markdown_strips_frontmatter_and_preserves_on_save_and_close() {
        let dir = unique_temp_dir("editor-non-note-frontmatter");
        std::fs::create_dir_all(&dir).unwrap();

        let md_path = dir.join("skill.md");
        std::fs::write(
            &md_path,
            "---\nname: test-skill\ntitle: \"Skill Guide\"\n---\n\n# Overview\nBody text.\n",
        )
        .unwrap();

        let mut app = TextEditorView::new(md_path.clone());
        assert!(
            !app.is_note,
            "a Markdown file outside a notes tier is not a note"
        );
        assert!(app.mode.is_markdown());
        assert_eq!(
            app.doc.text(),
            "# Overview\nBody text.\n",
            "YAML frontmatter must be held out of the editable body buffer"
        );
        assert_eq!(
            app.editor_chrome().title.as_deref(),
            Some("Skill Guide"),
            "parsed frontmatter title must surface in editor_chrome for any Markdown file"
        );

        app.doc.apply(EditorCommand::Move {
            movement: crate::editor::commands::Movement::DocEnd,
            extend: false,
        });
        app.doc.apply(EditorCommand::InsertText("More.\n".into()));
        app.last_edit = Some(Instant::now());
        app.explicit_save();
        assert_eq!(
            std::fs::read_to_string(&md_path).unwrap(),
            "---\nname: test-skill\ntitle: \"Skill Guide\"\n---\n\n# Overview\nBody text.\nMore.\n",
            "saving must recompose frontmatter + body losslessly"
        );
        drop(app);

        // Frontmatter-only Markdown file outside a note tier must never be auto-deleted on close.
        let empty_body_md = dir.join("frontmatter-only.md");
        let raw_fm = "---\nname: empty-skill\ntitle: \"Empty Skill\"\n---\n\n";
        std::fs::write(&empty_body_md, raw_fm).unwrap();
        let app = TextEditorView::new(empty_body_md.clone());
        assert!(!app.is_note);
        assert_eq!(app.doc.text(), "");
        drop(app);
        assert!(
            empty_body_md.exists(),
            "a frontmatter-only Markdown file outside a note tier must never be auto-deleted"
        );
        assert_eq!(std::fs::read_to_string(&empty_body_md).unwrap(), raw_fm);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn split_note_hides_frontmatter_and_extracts_title() {
        let raw = "---\ntitle: \"Groceries\"\nsource: \"scratchpad\"\n---\nmilk\neggs\n";
        let (header, body, title) = split_note(true, raw.to_string());
        assert_eq!(
            header.as_deref(),
            Some("---\ntitle: \"Groceries\"\nsource: \"scratchpad\"\n---\n")
        );
        assert_eq!(body, "milk\neggs\n");
        assert_eq!(title, "Groceries");
        // Recomposition is lossless.
        assert_eq!(format!("{}{body}", header.unwrap()), raw);
    }

    #[test]
    fn split_note_absorbs_blank_lines_after_fence_into_header() {
        // Captures write "---\n...\n---\n\n" — the blank line must live in the
        // hidden header, not the editable body, or it renders as dead space.
        let raw = "---\ntitle: \"\"\nsource: \"scratchpad\"\n---\n\nbody text\n";
        let (header, body, _) = split_note(true, raw.to_string());
        assert_eq!(
            header.as_deref(),
            Some("---\ntitle: \"\"\nsource: \"scratchpad\"\n---\n\n")
        );
        assert_eq!(body, "body text\n");
        // Recomposition is lossless.
        assert_eq!(format!("{}{body}", header.unwrap()), raw);
    }

    #[test]
    fn split_note_passes_through_non_notes_and_headerless_content() {
        let raw = "---\ntitle: \"x\"\n---\nbody\n";
        let (header, body, title) = split_note(false, raw.to_string());
        assert!(header.is_none());
        assert_eq!(body, raw);
        assert!(title.is_empty());

        let plain = "just text, no frontmatter\n";
        let (header, body, _) = split_note(true, plain.to_string());
        assert!(header.is_none());
        assert_eq!(body, plain);
    }

    #[test]
    fn title_rewrite_roundtrips_through_split() {
        let raw = "---\ntitle: \"\"\nsource: \"scratchpad\"\n---\nbody line\n";
        let updated = crate::notes::set_title_in_content(raw, "New Title");
        let (header, body, title) = split_note(true, updated);
        assert_eq!(title, "New Title");
        assert_eq!(body, "body line\n");
        assert!(header.unwrap().contains("source: \"scratchpad\""));
    }

    #[test]
    fn note_path_identity_matches_existing_file_aliases() {
        let dir = unique_temp_dir("plexi-note-identity");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("note.md");
        std::fs::write(&path, "hello").expect("write note");
        let alias = dir.join(".").join("note.md");

        assert_eq!(note_path_identity(&path), note_path_identity(&alias));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn note_path_identity_matches_missing_file_when_parent_exists() {
        let dir = unique_temp_dir("plexi-note-missing-identity");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("missing.md");
        let alias = dir.join(".").join("missing.md");

        assert_eq!(note_path_identity(&path), note_path_identity(&alias));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_note_atomically_replaces_existing_file_contents() {
        let dir = unique_temp_dir("plexi-note-atomic-write");
        let path = dir.join("note.md");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(&path, "old contents").expect("seed note");

        write_note_atomically(&path, b"new contents", Durability::Fsync).expect("atomic write");

        assert_eq!(
            std::fs::read_to_string(&path).expect("read note"),
            "new contents"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read temp dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files should be cleaned up");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A save through `path`, as Cmd+S does it.
    fn type_and_save(app: &mut TextEditorView, text: &str) {
        app.doc.apply(EditorCommand::SelectAll);
        app.doc.apply(EditorCommand::InsertText(text.into()));
        app.last_edit = Some(Instant::now());
        app.explicit_save();
    }

    #[test]
    fn save_through_symlink_writes_the_target_and_keeps_the_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let target = real.join("target.sh");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).unwrap();
        // A relative link to a second link: the save follows the whole chain.
        std::os::unix::fs::symlink("real/target.sh", dir.path().join("middle")).unwrap();
        let link = dir.path().join("link.sh");
        std::os::unix::fs::symlink("middle", &link).unwrap();

        let mut app = TextEditorView::new(link.clone());
        type_and_save(&mut app, "new");

        assert_eq!(app.last_save_result.as_deref(), Some("ok"));
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("middle"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
        assert_eq!(std::fs::read_dir(&real).unwrap().count(), 1, "no temp left");
    }

    #[test]
    fn save_through_dangling_symlink_fails_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone").join("target.md");
        let link = dir.path().join("link.md");
        std::os::unix::fs::symlink(&missing, &link).unwrap();

        let mut app = TextEditorView::new(link.clone());
        type_and_save(&mut app, "new");

        let result = app.last_save_result.clone().unwrap();
        assert!(result.starts_with("error:"), "{result}");
        assert!(result.contains(&link.display().to_string()), "{result}");
        assert!(app.last_edit.is_some(), "failed save stays dirty");
        assert_eq!(std::fs::read_link(&link).unwrap(), missing);
        assert!(!missing.parent().unwrap().exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        app.last_edit = None;
    }

    #[test]
    fn emptying_a_symlinked_note_empties_the_target_and_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join(".plexi").join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let target = dir.path().join("shared.md");
        std::fs::write(&target, "old").unwrap();
        let link = notes.join("shared.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(crate::notes::tier_root_for_note(&link).is_some());

        let mut app = TextEditorView::new(link.clone());
        type_and_save(&mut app, "");
        drop(app);

        assert!(link.is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
    }

    #[test]
    fn watcher_sees_an_external_write_to_a_symlink_target() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let target = real.join("target.txt");
        std::fs::write(&target, "seed").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut app = TextEditorView::new(link);
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());
        app.service_external(&wake);
        std::fs::write(&target, "outside").unwrap();
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        while app.doc.text() != "outside" {
            assert!(Instant::now() < deadline, "target write never seen");
            app.service_external(&wake);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn find_bar_recompute_finds_case_insensitive_char_ranges() {
        let mut bar = FindBar::new();
        bar.query = "hello".to_string();
        let content = "Hello world, hello there, HELLO!";
        bar.recompute(content);
        assert_eq!(
            bar.matches,
            vec![(0, 5), (13, 18), (26, 31)],
            "char-offset ranges for each case-insensitive match"
        );
        // Unicode before a match: offsets are chars, not bytes.
        let mut bar = FindBar::new();
        bar.query = "x".to_string();
        bar.recompute("émoji 😀 x");
        assert_eq!(bar.matches, vec![(8, 9)]);
    }

    #[test]
    fn find_bar_advance_wraps_around() {
        let mut bar = FindBar::new();
        bar.query = "x".to_string();
        let content = "x foo x bar x";
        bar.recompute(content);
        assert_eq!(bar.matches.len(), 3);
        assert_eq!(bar.current, 0);
        bar.advance(true);
        assert_eq!(bar.current, 1);
        bar.advance(true);
        assert_eq!(bar.current, 2);
        bar.advance(true);
        assert_eq!(bar.current, 0); // wraps
        bar.advance(false);
        assert_eq!(bar.current, 2); // wraps backward
    }

    #[test]
    fn find_bar_empty_query_produces_no_matches() {
        let mut bar = FindBar::new();
        bar.recompute("anything");
        assert!(bar.matches.is_empty());
    }

    fn find_regression_harness(
        file: &str,
        text: &str,
        query: &str,
    ) -> (
        egui_kittest::Harness<'static, TextEditorView>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("temp dir for find regression");
        let path = dir.path().join(file);
        std::fs::write(&path, text).expect("write find fixture");
        let mut app = TextEditorView::new(path);
        let mut bar = FindBar::new();
        bar.query = query.into();
        bar.recompute(text);
        app.find_bar = Some(bar);
        // `set_fonts` binds the `ui-medium` family on the next frame, so the
        // first frame only registers fonts (see src/ui/AGENTS.md).
        let mut fonts_ready = false;
        let harness = egui_kittest::Harness::new_ui_state(
            move |ui, app: &mut TextEditorView| {
                if !fonts_ready {
                    crate::ui::theme::setup_fonts(ui.ctx());
                    fonts_ready = true;
                    ui.ctx().request_repaint();
                    return;
                }
                let colors = crate::ui::theme::Colors::from_config(
                    &crate::ui::theme::preset_colors("catppuccin-mocha").unwrap(),
                );
                app.ui(
                    ui,
                    &ViewRenderContext {
                        colors: &colors,
                        pane_id: 1,
                        synthetic_input: false,
                    },
                );
            },
            app,
        );
        (harness, dir)
    }

    fn press_find_enter(h: &mut egui_kittest::Harness<'static, TextEditorView>, backwards: bool) {
        let modifiers = if backwards {
            egui::Modifiers::SHIFT
        } else {
            egui::Modifiers::NONE
        };
        let input = crate::app::input_router::PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            modifiers,
        );
        assert!(matches!(
            h.state_mut().handle_key(&input),
            KeyDisposition::Consumed
        ));
        h.run();
    }

    /// Horizontal offset of `column` on `line`, measured with the editor font.
    fn measured_x(
        h: &egui_kittest::Harness<'static, TextEditorView>,
        line: &str,
        column: usize,
    ) -> f32 {
        let font = egui::FontId::monospace(h.state().font_size);
        h.ctx.fonts_mut(|fonts| {
            fonts
                .layout_no_wrap(
                    line.chars().take(column).collect(),
                    font,
                    egui::Color32::WHITE,
                )
                .size()
                .x
        })
    }

    /// The whole selected match is inside the viewport on both axes, keeping
    /// the horizontal margin whenever the match is narrower than the pane.
    fn assert_match_revealed(h: &egui_kittest::Harness<'static, TextEditorView>, what: &str) {
        let app = h.state();
        let bar = app.find_bar.as_ref().expect("find bar open");
        let (start, end) = bar.matches[bar.current];
        let start = movement::char_to_cursor(app.doc.buffer(), start);
        let end = movement::char_to_cursor(app.doc.buffer(), end);
        assert!(
            app.view
                .cursor_visible(start, app.doc.buffer().line_count())
                && app.view.cursor_visible(end, app.doc.buffer().line_count()),
            "{what}: match rows {start:?}..{end:?} outside vertical viewport (scroll_y {})",
            app.view.scroll_y
        );
        if !app.mode.is_code() {
            return;
        }
        let margin = crate::editor::view::SCROLL_X_MARGIN;
        let left = measured_x(
            h,
            &movement::line_text(app.doc.buffer(), start.line),
            start.column,
        );
        let right = measured_x(
            h,
            &movement::line_text(app.doc.buffer(), end.line),
            end.column,
        );
        let (view_left, view_right) = (
            app.view.scroll_x,
            app.view.scroll_x + app.view.viewport_width,
        );
        // Glyph positions are pixel-snapped, so a summed prefix width can
        // differ from the laid-out caret x by about a pixel; the 8pt margin
        // is far outside this tolerance.
        let eps = 1.5;
        assert!(
            left >= view_left + margin - eps || view_left == 0.0 && left >= view_left - eps,
            "{what}: match start {left} violates margin in {view_left}..{view_right}"
        );
        if right - left <= app.view.viewport_width - 2.0 * margin {
            assert!(
                right <= view_right - margin + eps,
                "{what}: match end {right} violates margin in {view_left}..{view_right}"
            );
        }
    }

    // layout-surface: src/app/text_editor_view.rs::draw_find_bar
    // layout-states: panes 100/140/180/250 wide by 100/120/200 tall; query with one match; replace row inline, stacked or collapsed; header kept at every size; scene editor-find-bar captures Dusk and Dawn screenshots at large, small and narrow sizes
    // layout-minimum: Find row always present with the clear action; count degrades full, compact, hidden; Replace and All are required actions that stack under the input, then the replace block collapses before the editor drops under two lines
    // layout-surface: src/ui/search_bar.rs
    // layout-states: SearchBar as embedded in the editor find bar: query with one match, panes 100/140/180/250 wide; count degrades full, compact, hidden. The Explorer folder filter's clickable scope label at wide and narrow windows; other Explorer wiring is covered by file_browser tests, not by these fixtures
    // layout-minimum: Clear is a required slot; icon and input yield last; the status badge is optional and hides before the input drops under its minimum
    #[test]
    fn find_bar_and_header_stay_inside_pane_at_every_size() {
        use egui_kittest::kittest::{NodeT, Queryable};
        for width in [100.0_f32, 140.0, 180.0, 250.0] {
            for height in [100.0_f32, 120.0, 200.0] {
                let (mut h, _dir) = find_regression_harness("find.rs", "abcdefgh\n", "abcdefgh");
                h.set_size(egui::vec2(width, height));
                h.run();
                let pane = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height));
                let mut seen = 0;
                for node in h.root().children_recursive() {
                    if !matches!(
                        node.accesskit_node().role(),
                        egui::accesskit::Role::Button
                            | egui::accesskit::Role::TextInput
                            | egui::accesskit::Role::Label
                    ) {
                        continue;
                    }
                    let rect = node.rect();
                    seen += 1;
                    assert!(
                        pane.expand(0.75).contains_rect(rect),
                        "{width}x{height}: {:?} {:?} escapes pane {rect:?}",
                        node.accesskit_node().role(),
                        node.accesskit_node().label()
                    );
                }
                assert!(seen > 0, "{width}x{height}: no controls found");
                // The header carries the save indicator and the scope switch;
                // it is never traded away for height.
                h.get_by_label("Saved");
                h.get_by_label("find.rs");
                // Count and clear belong to the find row.
                h.get_by_label("\u{00d7}");
                // The badge is optional text: it degrades full, compact, then
                // hides when the input would drop under its minimum (the test
                // harness pane is 16pt narrower than the window).
                if width >= 180.0 {
                    assert!(
                        h.query_by_label("1 / 1").is_some() || h.query_by_label("1/1").is_some(),
                        "{width}x{height}: position count missing"
                    );
                }
                let view = &h.state().view;
                // Two lines whenever the replace block can be sacrificed for
                // them; the find row alone leaves what the pane has.
                let min_lines = if height >= 120.0 { 2.0 } else { 1.0 };
                assert!(
                    view.viewport_height >= min_lines * view.line_height - 0.5,
                    "{width}x{height}: editor squeezed to {} (line {})",
                    view.viewport_height,
                    view.line_height
                );
                if width >= 250.0 && height >= 200.0 {
                    h.get_by_label("Replace");
                    h.get_by_label("All");
                }
            }
        }
    }

    #[test]
    fn find_bar_plan_reflows_then_collapses_replace_row() {
        let buttons = [50.0, 30.0];
        let tall = 400.0;
        let min_editor = 36.0;
        let plan = |w: f32, h: f32| plan_find_bar(w, h, min_editor, buttons).replace;
        assert_eq!(plan(300.0, tall), ReplaceLayout::Inline);
        // Buttons still fit once the input would drop under its minimum.
        assert_eq!(plan(130.0, tall), ReplaceLayout::Stacked);
        // Required buttons themselves no longer fit.
        assert_eq!(plan(60.0, tall), ReplaceLayout::Hidden);
        // Height collapses the replace block before the editor is squeezed.
        let inline_h = FindBarPlan {
            replace: ReplaceLayout::Inline,
        }
        .height();
        assert_eq!(plan(300.0, inline_h + min_editor), ReplaceLayout::Inline);
        assert_eq!(
            plan(300.0, inline_h + min_editor - 0.5),
            ReplaceLayout::Hidden
        );
        // Every plan keeps the editor at least its minimum, except when even
        // the find row alone leaves less (below any supported pane height).
        for w in 0..400 {
            for h in 0..400 {
                let p = plan_find_bar(w as f32, h as f32, min_editor, buttons);
                if p.replace != ReplaceLayout::Hidden {
                    assert!(h as f32 - p.height() >= min_editor, "{w}x{h}: {p:?}");
                }
            }
        }
    }

    #[test]
    fn find_bar_shows_position_and_no_results() {
        use egui_kittest::kittest::Queryable;
        let (mut h, _dir) = find_regression_harness("find.rs", "ab ab ab\n", "ab");
        h.set_size(egui::vec2(300.0, 200.0));
        h.run();
        h.get_by_label("1 / 3");
        press_find_enter(&mut h, false);
        h.get_by_label("2 / 3");
        h.state_mut().find_bar.as_mut().unwrap().query = "zzz".into();
        h.state_mut()
            .find_bar
            .as_mut()
            .unwrap()
            .recompute("ab ab ab\n");
        h.run();
        h.get_by_label("No results");
    }

    #[test]
    fn find_replace_buttons_are_wired_to_replace_current_and_all() {
        use egui_kittest::kittest::Queryable;
        let (mut h, _dir) = find_regression_harness("find.rs", "foo bar foo\n", "foo");
        h.state_mut().find_bar.as_mut().unwrap().replace = "qux".into();
        h.set_size(egui::vec2(300.0, 200.0));
        h.run();
        h.get_by_label("Replace").click();
        h.run();
        assert_eq!(h.state().doc.text(), "qux bar foo\n");
        h.get_by_label("All").click();
        h.run();
        assert_eq!(h.state().doc.text(), "qux bar qux\n");
    }

    #[test]
    fn find_match_reveal_keeps_whole_match_visible_with_margin_in_narrow_code_pane() {
        let text = format!("{}abcdefgh{}\n", "x".repeat(80), "x".repeat(80));
        let (mut h, _dir) = find_regression_harness("find.rs", &text, "abcdefgh");
        h.set_size(egui::vec2(140.0, 140.0));
        h.run();
        let start_x = measured_x(&h, &"x".repeat(80), 80);
        // Returning to the match from the right: its end is visible, its
        // start is left of the viewport.
        h.state_mut().view.scroll_x = start_x + 10.0;
        h.state_mut().select_match((80, 88));
        h.run();
        assert_match_revealed(&h, "backward");
        // And arriving from the left: the end is right of the viewport.
        h.state_mut().view.scroll_x = 0.0;
        h.state_mut().select_match((80, 88));
        h.run();
        assert_match_revealed(&h, "forward");
    }

    #[test]
    fn find_match_reveal_handles_wide_characters_and_tabs() {
        let line = format!(
            "\t{}\u{4e16}\u{754c}\t{}\u{4e16}\u{754c}abcdefgh{}\n",
            "\u{4e16}".repeat(30),
            "x".repeat(30),
            "\t".repeat(20)
        );
        let (mut h, _dir) = find_regression_harness("find.rs", &line, "abcdefgh");
        h.set_size(egui::vec2(160.0, 140.0));
        h.run();
        let start = line.chars().position(|c| c == 'a').unwrap();
        h.state_mut().view.scroll_x = 0.0;
        h.state_mut().select_match((start, start + 8));
        h.run();
        assert_match_revealed(&h, "wide chars and tabs");
    }

    #[test]
    fn find_match_reveal_straddling_soft_wrapped_rows_shows_both_rows() {
        let paragraph = "alpha beta gamma delta epsilon zeta eta theta iota kappa ".repeat(8);
        let text = format!("{}{paragraph}\n{}", "pad\n".repeat(30), "pad\n".repeat(30));
        let (mut h, _dir) = find_regression_harness("find.md", &text, "kappa alpha");
        h.set_size(egui::vec2(220.0, 140.0));
        h.run();
        let bar_len = h.state().find_bar.as_ref().unwrap().matches.len();
        assert!(bar_len >= 2, "fixture has wrapped matches");
        for _ in 0..bar_len {
            press_find_enter(&mut h, false);
            assert_match_revealed(&h, "wrapped markdown");
        }
    }

    #[test]
    fn find_navigation_keeps_each_match_visible_on_both_axes() {
        let line = format!("{}abcdefgh{}abcdefgh\n", "x".repeat(80), "x".repeat(80));
        let text = format!("{line}{}{line}", "other\n".repeat(20));
        let (mut h, _dir) = find_regression_harness("find.rs", &text, "abcdefgh");
        h.set_size(egui::vec2(180.0, 140.0));
        h.run();
        for backwards in [false, false, false, false, true, true, true, true] {
            press_find_enter(&mut h, backwards);
            assert_eq!(h.state().doc.selected_text(), "abcdefgh");
            assert_match_revealed(&h, "navigation");
        }
    }

    #[test]
    fn replace_reveals_the_caret_not_the_stale_match() {
        let text = format!(
            "foo{}foo\n{}foo{}foo\n",
            "x".repeat(200),
            "pad\n".repeat(3),
            "x".repeat(200)
        );
        let replacement = "y".repeat(60);
        for all in [false, true] {
            let (mut h, _dir) = find_regression_harness("find.rs", &text, "foo");
            h.state_mut().find_bar.as_mut().unwrap().replace = replacement.clone();
            h.set_size(egui::vec2(160.0, 160.0));
            h.run();
            if all {
                h.state_mut().replace_all();
            } else {
                h.state_mut().replace_current();
            }
            h.run();
            let app = h.state();
            let caret = app.doc.cursor();
            let caret_x = measured_x(
                &h,
                &movement::line_text(app.doc.buffer(), caret.line),
                caret.column,
            );
            assert!(
                app.view
                    .cursor_visible(caret, app.doc.buffer().line_count())
                    && caret_x >= app.view.scroll_x
                    && caret_x <= app.view.scroll_x + app.view.viewport_width,
                "replace(all={all}): caret {caret:?} x={caret_x} outside {}..{}",
                app.view.scroll_x,
                app.view.scroll_x + app.view.viewport_width
            );
        }
    }

    #[test]
    fn replace_current_and_replace_all_route_through_document() {
        let dir = unique_temp_dir("notes-replace");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("replace.md");
        std::fs::write(&path, "foo bar foo baz foo").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        let mut bar = FindBar::new();
        bar.query = "foo".to_string();
        bar.replace = "qux".to_string();
        bar.recompute(&app.doc.text());
        app.find_bar = Some(bar);

        app.replace_current();
        assert_eq!(app.doc.text(), "qux bar foo baz foo");
        assert!(app.last_edit.is_some(), "replace marks the buffer dirty");
        // Each replace is undoable through the shared history.
        app.doc.apply(EditorCommand::Undo);
        assert_eq!(app.doc.text(), "foo bar foo baz foo");
        if let Some(bar) = &mut app.find_bar {
            let text = "foo bar foo baz foo".to_string();
            bar.recompute(&text);
        }

        app.replace_all();
        assert_eq!(app.doc.text(), "qux bar qux baz qux");
        assert!(app.find_bar.as_ref().unwrap().matches.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn select_match_selects_without_dirtying_the_buffer() {
        let dir = unique_temp_dir("notes-select-match");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sel.md");
        std::fs::write(&path, "alpha beta gamma").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        let before = app.doc.revision();
        app.select_match((6, 10));
        assert_eq!(app.doc.selected_text(), "beta");
        assert_eq!(app.doc.revision(), before, "selection is not an edit");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn autosave_debounce_only_fires_after_the_delay() {
        let dir = unique_temp_dir("notes-autosave-debounce");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("debounce.md");
        std::fs::write(&path, "seed").unwrap();
        let mut app = TextEditorView::new_for_test_note(path.clone());
        app.doc.apply(EditorCommand::Move {
            movement: crate::editor::commands::Movement::DocEnd,
            extend: false,
        });
        app.doc.apply(EditorCommand::InsertText(" more".into()));
        app.last_edit = Some(Instant::now());

        // Within the debounce window: no write happens.
        app.maybe_autosave();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed");
        assert!(app.last_edit.is_some());

        // A keystroke mid-window pushes the deadline out (autosave race:
        // the save must reflect the latest edit, never a stale buffer).
        app.doc.apply(EditorCommand::InsertText("!".into()));
        app.last_edit = Some(Instant::now() - DEBOUNCE);
        app.maybe_autosave();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed more!");
        assert!(app.last_edit.is_none(), "successful save clears dirty");
        assert_eq!(app.last_save_result.as_deref(), Some("ok"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_failure_surfaces_error_and_stays_dirty() {
        let dir = unique_temp_dir("notes-save-failure");
        std::fs::create_dir_all(&dir).unwrap();
        // Parent "note.md" is a *file*, so create_dir_all for the child's
        // parent fails and the save errors.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "in the way").unwrap();
        let path = blocker.join("child.md");
        let mut app = TextEditorView::new(path);
        app.doc.apply(EditorCommand::InsertText("content".into()));
        app.last_edit = Some(Instant::now());
        app.explicit_save();
        assert!(
            app.last_save_result
                .as_deref()
                .is_some_and(|r| r.starts_with("error:")),
            "failed save surfaces an error result, got {:?}",
            app.last_save_result
        );
        assert!(app.last_edit.is_some(), "failed save stays dirty for retry");
        // Silence the Drop-flush retry against the same broken path.
        app.doc.apply(EditorCommand::Undo);
        app.last_edit = None;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reopen_round_trips_body_and_frontmatter() {
        let dir = unique_temp_dir("notes-reopen");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(
            &path,
            "---\ntitle: \"Trip\"\nsource: \"scratchpad\"\n---\npacking list\n",
        )
        .unwrap();
        {
            let mut app = TextEditorView::new_for_test_note(path.clone());
            assert_eq!(app.doc.text(), "packing list\n");
            app.doc.apply(EditorCommand::Move {
                movement: crate::editor::commands::Movement::DocEnd,
                extend: false,
            });
            app.doc.apply(EditorCommand::InsertText("tent\n".into()));
            app.last_edit = Some(Instant::now());
            app.flush();
        }
        let reopened = TextEditorView::new_for_test_note(path.clone());
        assert_eq!(reopened.doc.text(), "packing list\ntent\n");
        assert_eq!(reopened.note_title, "Trip");
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .starts_with("---\ntitle: \"Trip\""));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn detect_mode_routes_notes_markdown_code_and_plain() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(
            detect_mode(&p("/x/scratch.txt"), true),
            EditorMode::Markdown { live_preview: true }
        );
        assert_eq!(
            detect_mode(&p("/x/readme.MD"), false),
            EditorMode::Markdown { live_preview: true }
        );
        assert_eq!(
            detect_mode(&p("/x/main.rs"), false),
            EditorMode::Code {
                language: "rs".into()
            }
        );
        assert_eq!(
            detect_mode(&p("/x/script.PY"), false),
            EditorMode::Code {
                language: "py".into()
            }
        );
        assert_eq!(
            detect_mode(&p("/x/Cargo.toml"), false),
            EditorMode::Code {
                language: "toml".into()
            }
        );
        assert_eq!(
            detect_mode(&p("/x/notes.txt"), false),
            EditorMode::PlainText
        );
        assert_eq!(
            detect_mode(&p("/x/no-extension"), false),
            EditorMode::PlainText
        );
        assert_eq!(detect_mode(&p("/x/data.xyz"), false), EditorMode::PlainText);
    }

    #[test]
    fn is_text_editable_ext_claims_prose_and_code_but_not_binary() {
        for ext in [
            "md", "MD", "markdown", "txt", "rs", "py", "TOML", "json", "log", "csv",
        ] {
            assert!(is_text_editable_ext(ext), "{ext} should be text-editable");
        }
        for ext in ["png", "jpg", "mp4", "pdf", "wasm", "zip", ""] {
            assert!(
                !is_text_editable_ext(ext),
                "{ext} should not be text-editable"
            );
        }
    }

    #[test]
    fn code_mode_file_saves_source_text_verbatim() {
        let dir = unique_temp_dir("code-mode-save");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("main.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let mut app = TextEditorView::new(path.clone());
        assert!(app.mode.is_code());
        assert!(app.highlighter.is_some(), "rust syntax is bundled");
        app.doc.apply(EditorCommand::SetCursor(Cursor::new(0, 0)));
        app.doc
            .apply(EditorCommand::InsertText("// unicode: café 😀\n".into()));
        app.last_edit = Some(Instant::now());
        app.flush();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "// unicode: café 😀\nfn main() {}\n",
            "code mode never rewrites source text"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn preview_toggle_preserves_caret_selection_scroll_and_history() {
        let dir = unique_temp_dir("notes-preview-toggle");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("preview.md");
        std::fs::write(&path, "# Title\n\npara **bold** text\n\n- item").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        assert!(
            app.mode.is_live_preview(),
            "markdown defaults to live preview"
        );
        assert!(app.md_cache.is_some());

        app.doc.apply(EditorCommand::SetCursor(Cursor::new(2, 1)));
        app.doc.apply(EditorCommand::ExtendTo(Cursor::new(2, 4)));
        app.view.set_scroll_y(12.5, app.doc.buffer().line_count());
        let before = app.doc.semantic_state(app.view.scroll_y);

        app.toggle_preview_mode();
        assert_eq!(
            app.mode,
            EditorMode::Markdown {
                live_preview: false
            }
        );
        assert_eq!(app.doc.semantic_state(app.view.scroll_y), before);
        let state = crate::app::view_trait::View::semantic_state(&app).unwrap();
        assert_eq!(state["preview_mode"], "source");
        assert_eq!(state["editor_mode"], "markdown:source");

        app.toggle_preview_mode();
        assert_eq!(app.doc.semantic_state(app.view.scroll_y), before);
        let state = crate::app::view_trait::View::semantic_state(&app).unwrap();
        assert_eq!(state["preview_mode"], "live_preview");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn semantic_active_block_tracks_caret_across_blocks_without_edits() {
        let dir = unique_temp_dir("notes-active-block");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blocks.md");
        std::fs::write(&path, "# Head\n\n- one\n- two\n\n```\ncode\n```").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        let revision = app.doc.revision();

        let block_at = |app: &TextEditorView| {
            let s = crate::app::view_trait::View::semantic_state(app).unwrap();
            (
                s["active_markdown_block"]["kind"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                s["active_markdown_block"]["source"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        };
        app.doc.apply(EditorCommand::SetCursor(Cursor::new(0, 2)));
        assert_eq!(block_at(&app), ("Heading(1)".into(), "# Head".into()));
        app.doc.apply(EditorCommand::SetCursor(Cursor::new(3, 1)));
        assert_eq!(block_at(&app), ("ListItem".into(), "- two".into()));
        app.doc.apply(EditorCommand::SetCursor(Cursor::new(6, 0)));
        let (kind, source) = block_at(&app);
        assert_eq!(kind, "CodeFence");
        assert_eq!(source, "```\ncode\n```");

        // Active-block transitions are pure reads: no text, selection-history,
        // or undo mutation.
        assert_eq!(app.doc.revision(), revision);
        assert!(!app.doc.semantic_state(0.0).can_undo);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn fixture_png() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("notes-drop.png")
    }

    #[test]
    fn drop_file_copies_image_to_assets_and_inserts_one_undo_step() {
        let dir = unique_temp_dir("notes-drop-image");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "seed\n").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        app.doc.apply(EditorCommand::Move {
            movement: crate::editor::commands::Movement::DocEnd,
            extend: false,
        });

        let result =
            crate::app::view_trait::View::drop_file(&mut app, &fixture_png().to_string_lossy())
                .expect("decodable image drop accepted");
        assert_eq!(result["result"], "accepted");
        let asset = result["asset"].as_str().unwrap().to_string();
        assert!(asset.starts_with("assets/notes-drop-"), "{asset}");
        let asset_path = dir.join(&asset);
        assert!(asset_path.is_file(), "asset copied to {asset_path:?}");
        assert_eq!(
            std::fs::read(&asset_path).unwrap(),
            std::fs::read(fixture_png()).unwrap()
        );
        assert_eq!(app.doc.text(), format!("seed\n![]({asset})"));
        assert!(app.last_edit.is_some(), "drop dirties the note");

        // Exactly one undo step removes the reference; the asset survives.
        app.doc.apply(EditorCommand::Undo);
        assert_eq!(app.doc.text(), "seed\n");
        assert!(asset_path.is_file(), "undo never deletes the copied asset");
        app.last_edit = None;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn drop_into_a_tier_note_keeps_the_asset_inside_the_tier() {
        let base = unique_temp_dir("notes-drop-tier");
        let root = base.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let tier = crate::host::state_scope::context_notes_dir(&root);
        std::fs::create_dir_all(&tier).unwrap();
        let path = tier.join("current.md");
        std::fs::write(&path, "").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);

        let result =
            crate::app::view_trait::View::drop_file(&mut app, &fixture_png().to_string_lossy())
                .expect("tier drop accepted");
        let asset = result["asset"].as_str().unwrap();
        // A tier is flat and owns its own `assets/`, so the reference is a plain
        // child path — and the file stays inside the context root, which is what
        // lets a project's notes and attachments move together.
        assert!(
            asset.starts_with("assets/notes-drop-"),
            "reference must be tier-relative, not `../assets/`: {asset}"
        );
        let stored = tier.join("assets").join(asset.rsplit('/').next().unwrap());
        assert!(stored.is_file(), "asset stored at {stored:?}");
        assert!(
            stored.starts_with(&root),
            "a context tier's attachments must stay inside the context root"
        );
        app.last_edit = None;
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn drop_file_dedupes_identical_content() {
        let dir = unique_temp_dir("notes-drop-dedupe");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        let source = fixture_png().to_string_lossy().into_owned();

        let first = crate::app::view_trait::View::drop_file(&mut app, &source).unwrap();
        let second = crate::app::view_trait::View::drop_file(&mut app, &source).unwrap();
        assert_eq!(first["asset"], second["asset"]);
        assert_eq!(second["deduped"], true);
        let assets: Vec<_> = std::fs::read_dir(dir.join("assets"))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(assets.len(), 1, "identical content stored once");
        app.last_edit = None;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn drop_file_rejects_undecodable_content_without_mutating_note() {
        let dir = unique_temp_dir("notes-drop-reject");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "body\n").unwrap();
        // A .png extension with non-image bytes must still be rejected:
        // validation is by decodable content, never extension.
        let fake = dir.join("fake.png");
        std::fs::write(&fake, b"not an image at all").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);

        let err = crate::app::view_trait::View::drop_file(&mut app, &fake.to_string_lossy())
            .expect_err("undecodable content rejected");
        assert!(err.contains("not a decodable image"), "{err}");
        assert_eq!(app.doc.text(), "body\n", "note unchanged");
        assert!(!dir.join("assets").exists(), "no asset dir created");
        assert_eq!(app.last_drop_result.as_ref().unwrap()["result"], "rejected");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn drop_file_inserts_remote_image_url_without_downloading() {
        let dir = unique_temp_dir("notes-drop-url");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);

        let url = "https://example.com/pic.png";
        let result = crate::app::view_trait::View::drop_file(&mut app, url).unwrap();
        assert_eq!(result["source_kind"], "url");
        assert_eq!(app.doc.text(), format!("![]({url})"));
        assert!(!dir.join("assets").exists(), "no download, no asset");

        // Non-http(s) schemes are rejected.
        let err = crate::app::view_trait::View::drop_file(&mut app, "ftp://example.com/x.png")
            .expect_err("non-http scheme rejected");
        assert!(err.contains("unsupported URL scheme"), "{err}");
        app.last_edit = None;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn create_or_edit_link_wraps_selection_in_one_undo_step() {
        let dir = unique_temp_dir("notes-link-create");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "visit plexi today").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        app.doc.apply(EditorCommand::SetCursor(Cursor::new(0, 6)));
        app.doc.apply(EditorCommand::ExtendTo(Cursor::new(0, 11)));

        app.create_or_edit_link();
        assert_eq!(app.doc.text(), "visit [plexi](url) today");
        // The `url` placeholder is selected for immediate typing.
        assert_eq!(app.doc.selected_text(), "url");
        app.doc.apply(EditorCommand::Undo);
        assert_eq!(app.doc.text(), "visit plexi today", "one undo step");

        // Ctrl+K inside an existing link selects its destination (no edit).
        app.doc.apply(EditorCommand::Redo);
        app.doc.apply(EditorCommand::SetCursor(Cursor::new(0, 8)));
        let revision = app.doc.revision();
        app.create_or_edit_link();
        assert_eq!(app.doc.selected_text(), "url");
        assert_eq!(app.doc.revision(), revision, "edit mode is selection-only");
        app.last_edit = None;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn focus_visible_link_walks_and_wraps() {
        let dir = unique_temp_dir("notes-link-focus");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "[A](http://a.test) mid [[wiki b]] end").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        app.doc.apply(EditorCommand::SetCursor(Cursor::new(0, 0)));

        app.focus_visible_link(true);
        assert_eq!(app.doc.selected_text(), "[A](http://a.test)");
        app.focus_visible_link(true);
        assert_eq!(app.doc.selected_text(), "[[wiki b]]");
        app.focus_visible_link(true); // wraps
        assert_eq!(app.doc.selected_text(), "[A](http://a.test)");
        app.focus_visible_link(false); // wraps backward
        assert_eq!(app.doc.selected_text(), "[[wiki b]]");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn activate_link_rejects_non_http_schemes() {
        let dir = unique_temp_dir("notes-link-scheme");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "x").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);
        let link = preview::LinkTarget {
            kind: LinkKind::Markdown,
            bytes: 0..1,
            dest: "javascript://alert(1)".to_string(),
            display: "x".to_string(),
        };
        app.activate_link(&link);
        let activation = app.last_link_activation.clone().unwrap();
        assert_eq!(activation["outcome"], "open_failed");
        assert!(activation["detail"]
            .as_str()
            .unwrap()
            .contains("non-http(s)"));
        assert!(app.pending_commands.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn internal_link_resolution_is_deterministic_and_never_creates_files() {
        let dir = unique_temp_dir("notes-link-internal");
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("other.md");
        std::fs::write(&target, "target note").unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "[other](other.md) [gone](missing.md)").unwrap();
        let mut app = TextEditorView::new_for_test_note(path);

        // Existing relative target opens via a queued SpawnPane command.
        let link = preview::link_targets(&app.doc.text())[0].clone();
        app.activate_link(&link);
        assert_eq!(
            app.last_link_activation.as_ref().unwrap()["outcome"],
            "opened_note"
        );
        let commands = crate::app::view_trait::View::take_pending_commands(&mut app);
        assert_eq!(commands.len(), 1);
        match &commands[0] {
            ViewCommand::SpawnPane { type_id, args, .. } => {
                assert_eq!(type_id, "text-editor");
                assert!(args[0].ends_with("other.md"));
            }
            _ => panic!("expected SpawnPane command"),
        }
        assert!(
            crate::app::view_trait::View::take_pending_commands(&mut app).is_empty(),
            "commands drain once"
        );

        // Missing target: deterministic missing outcome, no file created.
        let link = preview::link_targets(&app.doc.text())[1].clone();
        app.activate_link(&link);
        assert_eq!(
            app.last_link_activation.as_ref().unwrap()["outcome"],
            "missing"
        );
        assert!(
            !dir.join("missing.md").exists(),
            "never silently creates a file"
        );
        assert!(crate::app::view_trait::View::take_pending_commands(&mut app).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn wiki_link_resolution_creates_missing_and_opens_unique_match() {
        let profile = unique_temp_dir("notes-wiki-profile");
        std::fs::create_dir_all(&profile).unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.clone());
        let _shared = crate::config::set_test_shared_dir(profile.join("shared"));
        let notes_dir = crate::notes::global_notes_dir();
        std::fs::create_dir_all(&notes_dir).unwrap();
        std::fs::write(notes_dir.join("trip-ideas.md"), "packing").unwrap();

        let note_path = notes_dir.join("current.md");
        std::fs::write(&note_path, "[[trip-ideas]] and [[nowhere]]").unwrap();
        let mut app = TextEditorView::new_for_test_note(note_path);

        let links = preview::link_targets(&app.doc.text());
        app.activate_link(&links[0]);
        assert_eq!(
            app.last_link_activation.as_ref().unwrap()["outcome"],
            "opened_note"
        );
        let commands = crate::app::view_trait::View::take_pending_commands(&mut app);
        assert_eq!(commands.len(), 1);

        // Missing wiki target: created as a blank note under the notes dir and
        // opened (standard wiki behavior, stint 0506).
        app.activate_link(&links[1]);
        assert_eq!(
            app.last_link_activation.as_ref().unwrap()["outcome"],
            "created_note"
        );
        let created = notes_dir.join("nowhere.md");
        assert!(created.exists(), "missing wiki target must be created");
        assert_eq!(std::fs::read_to_string(&created).unwrap(), "");
        let commands = crate::app::view_trait::View::take_pending_commands(&mut app);
        assert_eq!(commands.len(), 1, "creation opens the new note in a pane");
        match &commands[0] {
            ViewCommand::SpawnPane { type_id, args, .. } => {
                assert_eq!(type_id, "text-editor");
                assert!(args[0].ends_with("nowhere.md"));
            }
            _ => panic!("expected SpawnPane command"),
        }
        let _ = std::fs::remove_dir_all(profile);
    }

    #[test]
    fn wiki_link_nested_existing_target_opens_without_truncating() {
        let profile = unique_temp_dir("notes-wiki-nested");
        std::fs::create_dir_all(&profile).unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.clone());
        let _shared = crate::config::set_test_shared_dir(profile.join("shared"));
        let notes_dir = crate::notes::global_notes_dir();
        std::fs::create_dir_all(notes_dir.join("project")).unwrap();
        let nested = notes_dir.join("project").join("idea.md");
        std::fs::write(&nested, "precious contents").unwrap();

        let note_path = notes_dir.join("current.md");
        std::fs::write(&note_path, "[[project/idea]]").unwrap();
        let mut app = TextEditorView::new_for_test_note(note_path);

        let links = preview::link_targets(&app.doc.text());
        app.activate_link(&links[0]);
        assert_eq!(
            app.last_link_activation.as_ref().unwrap()["outcome"],
            "opened_note"
        );
        assert_eq!(
            std::fs::read_to_string(&nested).unwrap(),
            "precious contents",
            "an existing nested target must never be truncated"
        );
        let _ = std::fs::remove_dir_all(profile);
    }

    #[test]
    fn wiki_link_creates_when_notes_root_absent() {
        let profile = unique_temp_dir("notes-wiki-fresh");
        std::fs::create_dir_all(&profile).unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.clone());
        let _shared = crate::config::set_test_shared_dir(profile.join("shared"));
        let notes_dir = crate::notes::global_notes_dir();
        // Deliberately do NOT create notes_dir — a fresh profile.
        assert!(!notes_dir.exists());
        // The source note lives elsewhere; only the wiki resolution matters.
        let note_path = profile.join("current.md");
        std::fs::write(&note_path, "[[first-note]]").unwrap();
        let mut app = TextEditorView::new(note_path);
        // Force note-mode resolution against the (absent) notes root.
        app.is_note = true;

        let (outcome, _) = app.resolve_wiki_link("first-note");
        assert_eq!(outcome, "created_note");
        assert!(notes_dir.join("first-note.md").exists());
        let _ = std::fs::remove_dir_all(profile);
    }

    #[test]
    fn wiki_link_create_refuses_paths_escaping_notes_dir() {
        let profile = unique_temp_dir("notes-wiki-escape");
        std::fs::create_dir_all(&profile).unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.clone());
        let _shared = crate::config::set_test_shared_dir(profile.join("shared"));
        let notes_dir = crate::notes::global_notes_dir();
        std::fs::create_dir_all(&notes_dir).unwrap();
        let note_path = notes_dir.join("current.md");
        std::fs::write(&note_path, "[[../escape]]").unwrap();
        let mut app = TextEditorView::new_for_test_note(note_path);

        let links = preview::link_targets(&app.doc.text());
        app.activate_link(&links[0]);
        assert_eq!(
            app.last_link_activation.as_ref().unwrap()["outcome"],
            "create_failed"
        );
        assert!(!notes_dir.parent().unwrap().join("escape.md").exists());
        assert!(crate::app::view_trait::View::take_pending_commands(&mut app).is_empty());
        let _ = std::fs::remove_dir_all(profile);
    }

    #[test]
    fn semantic_state_reports_link_and_image_targets_from_preview_parser() {
        let dir = unique_temp_dir("notes-semantic-links");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        // Everything on the first line: with a zero-height test viewport only
        // the first visible line window is reported.
        std::fs::write(
            &path,
            "[Plexi](https://plexiapp.com) [[wiki page]] ![alt](assets/p.png)",
        )
        .unwrap();
        let app = TextEditorView::new_for_test_note(path);
        let state = crate::app::view_trait::View::semantic_state(&app).unwrap();
        let targets: Vec<&str> = state["visible_link_targets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(targets, vec!["https://plexiapp.com", "wiki page"]);
        assert_eq!(state["visible_links"][0]["kind"], "markdown");
        assert_eq!(state["visible_links"][1]["kind"], "wiki");
        assert_eq!(state["visible_images"][0], "assets/p.png");
        assert_eq!(state["visible_image_details"][0]["alt"], "alt");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify_title("My Note Title"), "my-note-title");
    }

    #[test]
    fn slugify_collapses_special_chars() {
        assert_eq!(slugify_title("Hello, World!"), "hello-world");
    }

    #[test]
    fn slugify_empty_falls_back_to_note() {
        assert_eq!(slugify_title("---"), "note");
    }

    #[test]
    fn font_size_survives_serialize_restore_cycle() {
        let dir = unique_temp_dir("notes-font-size-persist");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "hello").unwrap();

        let mut app = TextEditorView::new(path.clone());
        app.adjust_font_size(FONT_SIZE_MAX);
        assert_eq!(app.font_size, FONT_SIZE_MAX);
        let state = crate::app::view_trait::View::serialize_state(&app).unwrap();
        assert_eq!(state["font_size"], FONT_SIZE_MAX as f64);

        let mut restored = TextEditorView::new(path.clone());
        assert_eq!(restored.font_size, FONT_SIZE_DEFAULT);
        crate::app::view_trait::View::restore_state(&mut restored, &state);
        assert_eq!(restored.font_size, FONT_SIZE_MAX);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn font_size_restore_clamps_out_of_range_value() {
        let dir = unique_temp_dir("notes-font-size-clamp");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "hello").unwrap();

        let mut app = TextEditorView::new(path);
        let state = serde_json::json!({ "font_size": FONT_SIZE_MAX + 100.0 });
        crate::app::view_trait::View::restore_state(&mut app, &state);
        assert_eq!(app.font_size, FONT_SIZE_MAX);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn font_size_restore_missing_key_keeps_default() {
        let dir = unique_temp_dir("notes-font-size-missing");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "hello").unwrap();

        let mut app = TextEditorView::new(path.clone());
        let state = serde_json::json!({ "path": path.to_string_lossy() });
        crate::app::view_trait::View::restore_state(&mut app, &state);
        assert_eq!(app.font_size, FONT_SIZE_DEFAULT);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn keyboard_re_enters_edit_mode_from_input_released_without_inserting_text() {
        let dir = unique_temp_dir("notes-keyboard-reenter");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "hello").unwrap();

        let mut app = TextEditorView::new(path);
        let key_ev = |key: egui::Key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };

        // 1. Escape sets input_released = true
        let esc_input = crate::app::input_router::PlexiInput::synthetic(
            vec![key_ev(egui::Key::Escape)],
            egui::Modifiers::NONE,
        );
        assert_eq!(
            crate::app::view_trait::View::handle_key(&mut app, &esc_input),
            KeyDisposition::Consumed
        );
        assert!(app.input_released);

        // 2. Enter clears input_released, sets reclaim_editor_focus, and does not insert "\n"
        let enter_input = crate::app::input_router::PlexiInput::synthetic(
            vec![key_ev(egui::Key::Enter)],
            egui::Modifiers::NONE,
        );
        assert_eq!(
            crate::app::view_trait::View::handle_key(&mut app, &enter_input),
            KeyDisposition::Consumed
        );
        assert!(!app.input_released);
        assert!(app.reclaim_editor_focus);
        assert_eq!(app.doc.text(), "hello");

        // 3. Escape again, then `i` (with Event::Text("i")) clears input_released, sets reclaim_editor_focus, and does not insert "i"
        app.reclaim_editor_focus = false;
        assert_eq!(
            crate::app::view_trait::View::handle_key(&mut app, &esc_input),
            KeyDisposition::Consumed
        );
        assert!(app.input_released);

        let i_input = crate::app::input_router::PlexiInput::synthetic(
            vec![key_ev(egui::Key::I), egui::Event::Text("i".to_string())],
            egui::Modifiers::NONE,
        );
        assert_eq!(
            crate::app::view_trait::View::handle_key(&mut app, &i_input),
            KeyDisposition::Consumed
        );
        assert!(!app.input_released);
        assert!(app.reclaim_editor_focus);
        assert_eq!(app.doc.text(), "hello");

        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod data_safety_tests {
    use super::*;
    use crate::app::view_trait::View;

    fn plain_file(name: &str, body: &str) -> (PathBuf, TextEditorView) {
        let dir = std::env::temp_dir().join(format!(
            "editor-safety-{name}-{}-{}",
            std::process::id(),
            crate::platform::clock::now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file.txt");
        std::fs::write(&path, body).unwrap();
        let app = TextEditorView::new(path.clone());
        (path, app)
    }

    fn type_text(app: &mut TextEditorView, text: &str) {
        app.doc.apply(EditorCommand::Move {
            movement: crate::editor::commands::Movement::DocEnd,
            extend: false,
        });
        app.doc.apply(EditorCommand::InsertText(text.into()));
        app.last_edit = Some(Instant::now());
    }

    #[test]
    fn failed_flush_cannot_switch_away_from_unsaved_document() {
        let (path, mut app) = plain_file("switch-conflict", "seed");
        type_text(&mut app, " mine");
        std::fs::write(&path, "agent version").unwrap();
        app.check_disk();
        let next = path.with_file_name("next.txt");
        std::fs::write(&next, "next").unwrap();
        app.restore_state(&serde_json::json!({"path":next}));
        assert_eq!(app.path, path);
        assert_eq!(app.doc.text(), "seed mine");
        assert!(app.last_edit.is_some());
    }

    #[test]
    fn conflicted_note_switch_discard_never_flushes_discarded_text() {
        let (path, mut app) = plain_file("note-switch-discard", "seed");
        app.is_note = true;
        type_text(&mut app, " mine");
        std::fs::write(&path, "external").unwrap();
        app.check_disk();
        let next = path.with_file_name("next.txt");
        std::fs::write(&next, "next").unwrap();
        app.restore_state(&serde_json::json!({"path": next}));
        assert_eq!(app.path, path);
        assert!(app.apply_prompt_choice(UnsavedChangesChoice::Discard));
        assert_eq!(app.path, next);
        assert_eq!(app.doc.text(), "next");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
    }

    #[test]
    fn note_close_flushes_before_process_exit_and_vetoes_failed_write() {
        let (path, mut app) = plain_file("close-flush", "seed");
        app.is_note = true;
        type_text(&mut app, " mine");
        assert!(app.request_close());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed mine");
        type_text(&mut app, " unsaved");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(!app.request_close(), "failed save must veto close");
        assert!(app.last_edit.is_some());
    }

    #[test]
    fn plain_file_is_not_autosaved_and_cmd_s_writes() {
        let (path, mut app) = plain_file("explicit", "seed");
        type_text(&mut app, " more");
        app.last_edit = Some(Instant::now() - DEBOUNCE * 5);
        app.maybe_autosave();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed");
        assert!(app.editor_chrome().dirty);
        assert_eq!(app.editor_chrome().save_indicator, "Unsaved");

        app.explicit_save();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed more");
        assert!(!app.editor_chrome().dirty);
    }

    #[test]
    fn cmd_s_on_a_clean_buffer_writes_nothing() {
        let (path, mut app) = plain_file("clean-save", "seed");
        std::fs::write(&path, "seed").unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        app.explicit_save();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
    }

    #[test]
    fn external_write_reloads_a_clean_buffer_and_keeps_the_caret() {
        let (path, mut app) = plain_file("reload", "hello world");
        app.select_byte_range(&(5..5));
        std::fs::write(&path, "hello brave new world").unwrap();
        assert!(app.check_disk());
        assert_eq!(app.doc.text(), "hello brave new world");
        assert_eq!(app.caret_byte(), 5);
        assert!(
            app.doc.revision() > 0,
            "a reload must not reuse revision 0 for new text"
        );
        assert!(app.last_edit.is_none());
        assert!(app.external.is_none());
    }

    #[test]
    fn our_own_write_echo_is_not_a_change() {
        let (_path, mut app) = plain_file("echo", "seed");
        type_text(&mut app, "!");
        app.explicit_save();
        assert!(!app.check_disk());
        assert!(app.external.is_none());
    }

    #[test]
    fn external_write_to_a_dirty_buffer_is_a_conflict_that_loses_nothing() {
        let (path, mut app) = plain_file("conflict", "seed");
        type_text(&mut app, " mine");
        std::fs::write(&path, "agent wrote this").unwrap();
        assert!(app.check_disk());
        assert_eq!(app.external, Some(ExternalChange::Modified));
        assert_eq!(app.editor_chrome().save_indicator, "Changed on disk");
        assert_eq!(app.doc.text(), "seed mine", "buffer kept");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "agent wrote this",
            "disk kept"
        );

        // Neither autosave nor an unprompted flush may pick a winner.
        app.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "agent wrote this");

        app.explicit_save();
        assert_eq!(app.prompt, Some(Prompt::Overwrite));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "agent wrote this");

        assert!(app.apply_prompt_choice(UnsavedChangesChoice::Overwrite));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed mine");
        assert!(app.external.is_none());
        assert!(app.last_edit.is_none());
    }

    #[test]
    fn conflict_reload_takes_the_disk_version() {
        let (path, mut app) = plain_file("conflict-reload", "seed");
        type_text(&mut app, " mine");
        std::fs::write(&path, "agent wrote this").unwrap();
        app.check_disk();
        app.explicit_save();
        assert!(app.apply_prompt_choice(UnsavedChangesChoice::Reload));
        assert_eq!(app.doc.text(), "agent wrote this");
        assert!(app.last_edit.is_none());
        assert!(app.external.is_none());
    }

    #[test]
    fn conflict_cancel_keeps_everything() {
        let (path, mut app) = plain_file("conflict-cancel", "seed");
        type_text(&mut app, " mine");
        std::fs::write(&path, "agent").unwrap();
        app.check_disk();
        app.explicit_save();
        assert!(app.apply_prompt_choice(UnsavedChangesChoice::Cancel));
        assert!(app.prompt.is_none());
        assert_eq!(app.doc.text(), "seed mine");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "agent");
    }

    #[test]
    fn deleting_the_file_is_shown_and_the_buffer_survives() {
        let (path, mut app) = plain_file("deleted", "seed");
        std::fs::remove_file(&path).unwrap();
        assert!(app.check_disk());
        assert_eq!(app.external, Some(ExternalChange::Deleted));
        assert_eq!(app.editor_chrome().save_indicator, "Deleted on disk");
        assert_eq!(app.doc.text(), "seed");
        type_text(&mut app, "!");
        app.explicit_save();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "seed!",
            "save recreates it"
        );
        assert!(app.external.is_none());
    }

    #[test]
    fn close_on_a_dirty_plain_file_prompts_and_discard_leaves_disk_alone() {
        let (path, mut app) = plain_file("close-discard", "seed");
        assert!(app.request_close(), "clean buffer closes without a prompt");
        type_text(&mut app, " mine");
        assert!(!app.request_close());
        assert!(matches!(
            app.prompt,
            Some(Prompt::Close {
                conflicted: false,
                ..
            })
        ));
        assert!(!app.wants_close());
        assert!(app.apply_prompt_choice(UnsavedChangesChoice::Discard));
        assert!(app.wants_close());
        drop(app);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed");
    }

    #[test]
    fn close_prompt_save_writes_then_closes_and_cancel_stays() {
        let (path, mut app) = plain_file("close-save", "seed");
        type_text(&mut app, " mine");
        assert!(!app.request_close());
        assert!(app.apply_prompt_choice(UnsavedChangesChoice::Cancel));
        assert!(!app.wants_close());
        assert!(!app.request_close());
        assert!(app.apply_prompt_choice(UnsavedChangesChoice::Save));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed mine");
        assert!(app.wants_close());
    }

    #[test]
    fn close_prompt_on_a_conflict_offers_overwrite_not_save() {
        let (path, mut app) = plain_file("close-conflict", "seed");
        type_text(&mut app, " mine");
        std::fs::write(&path, "agent").unwrap();
        app.check_disk();
        assert!(!app.request_close());
        assert!(matches!(
            app.prompt,
            Some(Prompt::Close {
                conflicted: true,
                ..
            })
        ));
        assert!(
            !app.apply_prompt_choice(UnsavedChangesChoice::Save),
            "save is not offered"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "agent");
    }

    #[test]
    fn host_external_io_reloads_clean_editor_with_experiments_off() {
        host_external_io_editor(false);
    }

    #[test]
    fn host_external_io_preserves_dirty_editor_with_experiments_off() {
        host_external_io_editor(true);
    }

    fn host_external_io_editor(dirty: bool) {
        let _experiments = crate::release::set_test_experiments(&[]);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.md");
        std::fs::write(&file, "seed").unwrap();
        let mut harness = crate::testing::HostHarness::new();
        harness.app.open_builtin_view_pane(
            Box::new(TextEditorView::new(file.clone())),
            crate::app::permissions::PluginPermissions::builtin(),
            dir.path().to_path_buf(),
            None,
            Some("split_h"),
            None,
        );
        let pane_id = harness
            .app
            .windows
            .iter()
            .flat_map(|w| w.panes.iter())
            .find_map(|(id, pane)| {
                (pane.as_view()?.runtime.type_id() == "text-editor").then_some(*id)
            })
            .unwrap();
        if dirty {
            harness
                .text_editor_mut(pane_id)
                .test_set_unsaved("my unsaved text");
        }
        // Only the production logic pass may arm and drain the watcher. A
        // hidden pass also proves that paint and focus are not prerequisites.
        harness.hidden_frame();
        std::thread::sleep(crate::testing::load_aware_timeout(Duration::from_millis(
            300,
        )));
        std::fs::write(&file, "agent text").unwrap();
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        loop {
            harness.hidden_frame();
            let editor = harness.text_editor_mut(pane_id);
            if (dirty && editor.external == Some(ExternalChange::Modified))
                || (!dirty && editor.doc.text() == "agent text")
                || Instant::now() >= deadline
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let editor = harness.text_editor_mut(pane_id);
        if dirty {
            assert_eq!(editor.external, Some(ExternalChange::Modified));
            assert_eq!(editor.doc.text(), "my unsaved text");
            editor.flush();
            editor.explicit_save();
            assert_eq!(editor.prompt, Some(Prompt::Overwrite));
        } else {
            assert_eq!(editor.doc.text(), "agent text");
            assert!(editor.external.is_none());
            assert!(editor.last_edit.is_none());
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "agent text");
        drop(harness);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "agent text");
    }

    #[test]
    fn watcher_delivers_an_external_write_through_service_external() {
        let (path, mut app) = plain_file("watch", "seed");
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> =
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new());
        assert!(!app.service_external(&wake), "arming alone changes nothing");
        std::thread::sleep(crate::testing::load_aware_timeout(Duration::from_millis(
            300,
        )));
        std::fs::write(&path, "from an agent").unwrap();
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        while Instant::now() < deadline && app.doc.text() != "from an agent" {
            app.service_external(&wake);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(app.doc.text(), "from an agent");
    }

    #[test]
    fn commands_editor_surfaces_misplaced_config_tables_inline() {
        let dir = tempfile::tempdir().unwrap();
        let cmds_path = dir.path().join("commands.toml");
        std::fs::write(
            &cmds_path,
            "[commands]\ngs = \"git status\"\n\n[keys]\n\"cmd+shift+p\" = \"run:gs\"\n",
        )
        .unwrap();

        let mut app = TextEditorView::new(cmds_path.clone());
        assert!(app.is_commands_file());
        assert!(
            app.commands_diagnostics
                .iter()
                .any(|d| d.to_string().contains("[keys] is ignored in")
                    && d.to_string().contains("config.toml")),
            "commands.toml editor must surface misplaced [keys] diagnostic inline, got: {:?}",
            app.commands_diagnostics
        );

        app.test_set_unsaved("[commands]\ngs = \"git status\"\n");
        app.explicit_save();
        assert!(
            app.commands_diagnostics.is_empty(),
            "saving valid commands.toml must clear inline diagnostics, got: {:?}",
            app.commands_diagnostics
        );
    }

    #[test]
    fn cmd_slash_toggles_comment_in_focused_editor_and_opens_shortcuts_overlay_outside_editor() {
        let mut h = crate::testing::HostHarness::new();
        let non_editor_pane = h.add_test_pane();
        h.focus_pane(non_editor_pane).run_frames(2);

        // Outside the built-in editor, Cmd+/ toggles the keyboard shortcuts overlay.
        assert!(!h.app.show_shortcuts);
        h.press_key(egui::Key::Slash, egui::Modifiers::COMMAND);
        assert!(
            h.app.show_shortcuts,
            "Cmd+/ outside the built-in editor must open the shortcuts overlay"
        );
        h.press_key(egui::Key::Slash, egui::Modifiers::COMMAND);
        assert!(
            !h.app.show_shortcuts,
            "Cmd+/ again must close the shortcuts overlay"
        );

        // Open commands.toml in the built-in editor and focus it.
        let dir = tempfile::tempdir().unwrap();
        let cmds_path = dir.path().join("commands.toml");
        std::fs::write(&cmds_path, "[commands]\nhello = \"echo hi\"\n").unwrap();
        h.app.open_config_in_editor(cmds_path.clone());
        let editor_id = h
            .app
            .find_open_text_editor_pane_any_window(&cmds_path)
            .expect("commands.toml open in editor");
        h.focus_pane(editor_id).run_frames(2);

        // Move cursor to line 1 (`hello = "echo hi"`) via ArrowDown and press Cmd+/.
        h.press_key(egui::Key::ArrowDown, egui::Modifiers::NONE);
        h.press_key(egui::Key::Slash, egui::Modifiers::COMMAND);
        assert!(
            !h.app.show_shortcuts,
            "Cmd+/ inside a focused editor pane must NOT open the shortcuts overlay"
        );
        assert_eq!(
            h.text_editor_mut(editor_id).doc.text(),
            "[commands]\n# hello = \"echo hi\"\n",
            "Cmd+/ must comment the current line in commands.toml"
        );

        // Cmd+Z undoes the comment toggle in a single undo step.
        h.press_key(egui::Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(
            h.text_editor_mut(editor_id).doc.text(),
            "[commands]\nhello = \"echo hi\"\n",
            "Cmd+Z must undo the Cmd+/ comment toggle in one step"
        );
    }
}

/// Stint 1236: the editor returns to where a file was left, through the pane
/// state across a host restart and through the host position store across a
/// close and reopen. A file changed on disk since then opens at the default.
#[cfg(test)]
mod position_memory_tests {
    use super::*;
    use crate::editor::view::ScrollAnchor;
    use crate::editor::{Cursor, Selection};
    use plexi_host_model::model::PaneId;
    use crate::testing::HostHarness;

    const TOP_LINE: usize = 120;

    fn long_body() -> String {
        (0..200)
            .map(|n| format!("line {n} of a long file\n"))
            .collect()
    }

    fn open_editor(h: &mut HostHarness, path: &Path) -> PaneId {
        let before: std::collections::HashSet<PaneId> =
            h.app.windows[0].panes.keys().copied().collect();
        h.app.open_builtin_view_pane(
            Box::new(TextEditorView::new(path.to_path_buf())),
            crate::app::permissions::PluginPermissions::builtin(),
            path.parent().expect("file has a parent").to_path_buf(),
            None,
            Some("split_h"),
            None,
        );
        let pane = *h.app.windows[0]
            .panes
            .keys()
            .find(|id| !before.contains(id))
            .expect("editor pane must have been inserted");
        h.focus_pane(pane);
        h.run_frames(3);
        pane
    }

    /// Scrolls `TOP_LINE` to the top of the viewport and selects a range a
    /// few lines below it, then returns what the editor holds after it settles.
    fn park(h: &mut HostHarness, pane: PaneId) -> (Selection, ScrollAnchor) {
        let editor = h.text_editor_mut(pane);
        let top = editor.view.line_top(TOP_LINE);
        editor.test_set_scroll_y(top);
        editor.test_select((TOP_LINE + 5, 2), (TOP_LINE + 6, 4));
        h.run_frames(2);
        let editor = h.text_editor_mut(pane);
        let parked = (editor.doc.selection(), editor.view.anchor);
        assert_eq!(
            parked.1.cursor.line, TOP_LINE,
            "setup: the viewport must be parked at line {TOP_LINE}"
        );
        assert!(parked.0.is_range(), "setup: a range must be selected");
        parked
    }

    fn assert_position(
        editor: &TextEditorView,
        selection: Selection,
        anchor: ScrollAnchor,
        what: &str,
    ) {
        assert_eq!(editor.doc.selection(), selection, "{what}: selection");
        assert_eq!(
            editor.view.anchor.cursor, anchor.cursor,
            "{what}: top visible source position"
        );
        assert!(
            (editor.view.anchor.offset - anchor.offset).abs() < 0.01,
            "{what}: scroll offset {} != {}",
            editor.view.anchor.offset,
            anchor.offset
        );
    }

    fn assert_default_position(editor: &TextEditorView, what: &str) {
        assert_eq!(
            editor.doc.selection(),
            Selection::default(),
            "{what}: caret"
        );
        assert_eq!(
            editor.view.anchor.cursor,
            Cursor::default(),
            "{what}: viewport must start at the top"
        );
    }

    #[test]
    fn pane_restore_after_restart_keeps_caret_and_scroll() {
        let mut h = HostHarness::new();
        let profile = h.profile_dir().to_path_buf();
        let path = h.workspace_root().join("long.txt");
        std::fs::write(&path, long_body()).unwrap();
        let pane = open_editor(&mut h, &path);
        let (selection, anchor) = park(&mut h, pane);
        assert!(h.app.save_workspace_now(), "workspace must save");

        // `h` stays alive, so its pane is never closed: only the saved pane
        // state can carry the position into the restarted host.
        let mut restored = HostHarness::from_profile_dir(&profile);
        assert_position(
            restored.text_editor_mut(pane),
            selection,
            anchor,
            "restored pane before its first frame",
        );
        restored.run_frames(3);
        assert_position(
            restored.text_editor_mut(pane),
            selection,
            anchor,
            "restored pane after rendering",
        );
    }

    #[test]
    fn closing_then_reopening_a_file_returns_to_the_saved_position() {
        let mut h = HostHarness::new();
        let _sibling = h.add_test_pane();
        let path = h.workspace_root().join("long.txt");
        std::fs::write(&path, long_body()).unwrap();
        let pane = open_editor(&mut h, &path);
        let (selection, anchor) = park(&mut h, pane);

        h.app.close_pane_by_id(pane);
        assert!(
            !crate::host::editor_positions::store_path().exists(),
            "closing a pane must only record the position in memory; \
             the store is written off the UI thread"
        );
        assert!(
            h.app.find_open_text_editor_pane_any_window(&path).is_none(),
            "setup: the editor pane must be closed"
        );

        let reopened = open_editor(&mut h, &path);
        assert_position(
            h.text_editor_mut(reopened),
            selection,
            anchor,
            "reopened file",
        );
    }

    /// Runs frames until `done` holds, failing with `what` at the deadline.
    fn run_frames_until(h: &mut HostHarness, what: &str, done: impl Fn(&HostHarness) -> bool) {
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
        while !done(&*h) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            h.run_frames(1);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_closed_files_position_reaches_disk_in_the_background() {
        let mut h = HostHarness::new();
        let _sibling = h.add_test_pane();
        let path = h.workspace_root().join("long.txt");
        std::fs::write(&path, long_body()).unwrap();
        let pane = open_editor(&mut h, &path);
        park(&mut h, pane);
        h.app.close_pane_by_id(pane);

        let store = crate::host::editor_positions::store_path();
        run_frames_until(&mut h, "the position store to be written", |_| {
            store.is_file()
        });
        let saved = std::fs::read_to_string(&store).unwrap();
        assert!(
            saved.contains("long.txt"),
            "the closed file must be in the store: {saved}"
        );
    }

    #[test]
    fn a_failed_background_save_shows_a_notice() {
        let mut h = HostHarness::new();
        h.app.notifications_enabled = true;
        let _sibling = h.add_test_pane();
        // A directory where the store file belongs: every write's final
        // rename fails.
        let store = crate::host::editor_positions::store_path();
        std::fs::create_dir_all(store.join("occupied")).unwrap();
        let path = h.workspace_root().join("long.txt");
        std::fs::write(&path, long_body()).unwrap();
        let pane = open_editor(&mut h, &path);
        park(&mut h, pane);
        h.app.close_pane_by_id(pane);

        run_frames_until(&mut h, "a save-failure notice", |h| {
            h.app
                .pending_notifications
                .iter()
                .any(|n| n.title == "Editor positions not saved")
        });
        assert!(
            store.join("occupied").is_dir(),
            "a failed save must leave what was there untouched"
        );
    }

    #[test]
    fn a_file_changed_on_disk_reopens_at_the_default_position() {
        let mut h = HostHarness::new();
        let _sibling = h.add_test_pane();
        let path = h.workspace_root().join("long.txt");
        std::fs::write(&path, long_body()).unwrap();
        let pane = open_editor(&mut h, &path);
        park(&mut h, pane);

        h.app.close_pane_by_id(pane);
        h.run_frames(1);
        std::fs::write(&path, format!("edited elsewhere\n{}", long_body())).unwrap();

        let reopened = open_editor(&mut h, &path);
        assert_default_position(h.text_editor_mut(reopened), "file changed on disk");
    }

    fn isolated_long_file() -> (
        tempfile::TempDir,
        crate::config::TestProfileDirGuard,
        PathBuf,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let guard = crate::config::set_test_profile_dir(profile);
        let path = dir.path().join("long.txt");
        std::fs::write(&path, long_body()).unwrap();
        (dir, guard, path)
    }

    #[test]
    fn saved_pane_position_is_ignored_when_the_file_changed() {
        let (_dir, _guard, path) = isolated_long_file();
        let mut app = TextEditorView::new(path.clone());
        app.test_select((50, 1), (50, 1));
        let state = app.serialize_state().expect("editor state");
        assert!(
            state.get("position").is_some(),
            "a clean editor must save its position in the pane state"
        );

        std::fs::write(&path, "rewritten\n").unwrap();
        let mut restored = TextEditorView::new(path.clone());
        restored.restore_state(&state);
        assert_default_position(&restored, "pane state for a changed file");
    }

    #[test]
    fn switching_files_in_place_returns_to_each_files_position() {
        let (dir, _guard, first) = isolated_long_file();
        let second = dir.path().join("second.txt");
        std::fs::write(&second, long_body()).unwrap();

        let mut app = TextEditorView::new(first.clone());
        app.test_select((70, 3), (72, 0));
        let selection = app.doc.selection();

        app.restore_state(&serde_json::json!({ "path": second.to_string_lossy() }));
        assert_eq!(app.path, second);
        assert_default_position(&app, "a file never opened before");

        app.restore_state(&serde_json::json!({ "path": first.to_string_lossy() }));
        assert_eq!(app.path, first);
        assert_eq!(
            app.doc.selection(),
            selection,
            "switching back must return to the first file's selection"
        );
    }
}
