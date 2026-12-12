//! Notes picker overlay (Cmd+O).
//!
//! Two halves: on the left a search field over one navigable list of visible
//! notes; on the right a wrapped, scrollable preview
//! of the selected note's body, marked when truncated. Keys:
//!   arrows / ⌘J ⌘K — navigate         ↵ — open in focused pane
//!   ⌘S — open in new pane              type — fuzzy-find (title, file name, body)
//!   ⌘C — copy the note body            ⌘X — copy and move to Trash
//!   ⌘⌫ / ⌘Del — move to Trash          ⌘Z — undo the last deletion
//!   Esc — clear the query, else close
//!
//! Deleting a note that is open in a text-editor pane closes that pane first so
//! the editor cannot write the file back, then moves the file to Trash; the
//! picker stays open. Copy and cut are optimistic: the picker closes in the
//! frame the key is pressed, the read and the trash run on a worker thread,
//! `App::logic` drains their results, and a failure shows as a notice toast.

use crate::app::text_editor_view::note_path_identity;
use crate::app::{FocusKind, PlexiApp};
use crate::file_browser::helpers::read_text_preview_while;
use crate::host::picker_sources::preview::PreviewLoader;
use crate::ui::style;
use crate::ui::{
    hints::{HintBar, HintGroup},
    list::ListRow,
    overlay::ModalShell,
    scope_switcher::{ScopeChoice, ScopeIcon, ScopeSwitcher},
    text_field::TextField,
};

const NOTES_PICKER_SCOPES: &[ScopeChoice] = &[
    ScopeChoice {
        label: "All notes",
        icon: ScopeIcon::AllNotes,
    },
    ScopeChoice {
        label: "Current project",
        icon: ScopeIcon::CurrentProject,
    },
];

pub(crate) fn notes_picker_chip_label<'a>(
    entry: &'a crate::notes::NotePickerEntry,
    root: &'a std::path::Path,
    global_notes: &std::path::Path,
) -> &'a str {
    entry.tier_label.as_deref().unwrap_or_else(|| {
        if crate::notes::context_notes_dir(root) == global_notes {
            "global"
        } else {
            root.file_name().and_then(|name| name.to_str()).unwrap_or("project")
        }
    })
}

/// The widest common `note_age_label`; reserving it keeps the title column
/// one width down the list.
const NOTE_AGE_COLUMN_SAMPLE: &str = "Yesterday";

/// Compact age of a note for its picker row: "now" under a minute (and for
/// timestamps ahead of `now`), then "5m", "3h" inside a day, then by calendar
/// day in `now`'s zone: "Yesterday", "3d" up to six days, and the date ("Nov
/// 12", with the year when it differs) from seven days on.
pub(crate) fn note_age_label<Tz: chrono::TimeZone>(
    modified: Option<std::time::SystemTime>,
    now: &chrono::DateTime<Tz>,
) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    use chrono::Datelike;
    let modified = chrono::DateTime::<chrono::Utc>::from(modified?).with_timezone(&now.timezone());
    let elapsed = now.clone().signed_duration_since(modified.clone());
    if elapsed < chrono::TimeDelta::minutes(1) {
        return Some("now".into());
    }
    if elapsed < chrono::TimeDelta::hours(1) {
        return Some(format!("{}m", elapsed.num_minutes()));
    }
    if elapsed < chrono::TimeDelta::days(1) {
        return Some(format!("{}h", elapsed.num_hours()));
    }
    let days = (now.date_naive() - modified.date_naive()).num_days();
    Some(match days {
        // A 25-hour DST day can hold 24 hours of elapsed time.
        ..=0 => format!("{}h", elapsed.num_hours()),
        1 => "Yesterday".into(),
        2..=6 => format!("{days}d"),
        _ if modified.year() == now.year() => modified.format("%b %-d").to_string(),
        _ => modified.format("%b %-d, %Y").to_string(),
    })
}

/// Recoverable destination returned by the platform trash operation. Shared
/// with the cut worker thread, so implementations are `Send + Sync`.
pub(crate) trait NotesTrash: Send + Sync {
    fn trash(&self, path: &std::path::Path) -> Result<std::path::PathBuf, String>;
}

pub(crate) struct DeletedNote {
    entry: crate::notes::NotePickerEntry,
    index: usize,
    trashed_path: std::path::PathBuf,
    context_root: std::path::PathBuf,
    at: std::time::Instant,
    closed_editor: bool,
}

/// What a cached preview was read at. A different modified time or length
/// means the note was rewritten since, so the cache is stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NoteStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
}

impl NoteStamp {
    fn of(path: &std::path::Path) -> std::io::Result<Self> {
        let metadata = std::fs::metadata(path)?;
        Ok(Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
        })
    }
}

/// The preview half's cached note body. `checked` is cleared whenever the
/// picker closes, so the next open stats the note once before trusting it.
pub(crate) struct NotePreview {
    path: std::path::PathBuf,
    stamp: Option<NoteStamp>,
    text: std::sync::Arc<str>,
    checked: bool,
}

/// What a background preview load found.
enum PreviewLoad {
    /// The file still matches the stamp the cached text was read at.
    Unchanged,
    /// The note body as of `stamp`, or a readable error in its place.
    Fresh {
        stamp: Option<NoteStamp>,
        text: std::sync::Arc<str>,
    },
}

/// A preview stat-and-read running off the UI thread. Drained from
/// `App::logic`; a newer selection replaces it and its result is dropped.
pub(crate) struct NotePreviewJob {
    path: std::path::PathBuf,
    rx: std::sync::mpsc::Receiver<PreviewLoad>,
    // Dropping the job revokes the worker's weak token, even on A → B → A.
    _interest: std::sync::Arc<()>,
}

/// Worker body: one stat, and a read only when the stamp moved from `known`.
fn load_preview(
    path: &std::path::Path,
    known: Option<NoteStamp>,
    current: impl Fn() -> bool,
) -> Option<PreviewLoad> {
    if !current() {
        return None;
    }
    // Stamp before reading: a write landing mid-read leaves an older stamp,
    // so the next check re-reads rather than trusting a torn body.
    let stamp = NoteStamp::of(path).ok();
    if !current() {
        return None;
    }
    if stamp.is_some() && stamp == known {
        return Some(PreviewLoad::Unchanged);
    }
    let result = read_text_preview_while(path, &current);
    if !current() {
        return None;
    }
    let text: std::sync::Arc<str> = match result {
        Ok(preview) => {
            let body = crate::notes::note_body(&preview.body);
            if preview.truncated {
                log::info!("notes_picker: truncated preview for {path:?}");
                format!("Preview truncated\n{body}").into()
            } else {
                body.into()
            }
        }
        Err(e) => {
            log::warn!("notes_picker: preview read failed for {path:?}: {e}");
            format!("Could not read note: {e}").into()
        }
    };
    Some(PreviewLoad::Fresh { stamp, text })
}

/// Which picker chord started a background clipboard job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipKind {
    Copy,
    Cut,
}

impl ClipKind {
    fn verb(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Cut => "cut",
        }
    }
}

/// One finished step of a background copy or cut, sent from its worker.
enum ClipStep {
    /// The note body (capture envelope stripped), or why it could not be read.
    Read(Result<String, String>),
    /// Where the cut note went in Trash, or why it could not move.
    Trashed(Result<std::path::PathBuf, String>),
}

/// A Cmd+C / Cmd+X still finishing off the UI thread after the picker closed.
/// Everything the result needs is captured at the key press, so the drain
/// never looks it up from picker state that may have changed since.
pub(crate) struct NotesClipJob {
    kind: ClipKind,
    entry: crate::notes::NotePickerEntry,
    index: usize,
    context_root: std::path::PathBuf,
    closed_editor: bool,
    rx: std::sync::mpsc::Receiver<ClipStep>,
}

/// The note body the preview shows and the clipboard receives.
fn read_note_body(path: &std::path::Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map(|text| crate::notes::note_body(&text).to_string())
        .map_err(|e| e.to_string())
}

#[cfg(not(test))]
struct PlatformTrash;

// NSFileManager returns the actual location on the source volume, unlike a
// guessed ~/.Trash path: https://developer.apple.com/documentation/foundation/filemanager/trashitem(at:resultingitemurl:)
#[cfg(all(not(test), target_os = "macos"))]
impl NotesTrash for PlatformTrash {
    fn trash(&self, path: &std::path::Path) -> Result<std::path::PathBuf, String> {
        use objc2_foundation::{NSFileManager, NSString, NSURL};
        let path = path.to_str().ok_or("Note path is not valid UTF-8")?;
        // The cut worker calls this off the main thread, where no pool drains
        // autoreleased Foundation objects; scope one to this call.
        objc2::rc::autoreleasepool(|_pool| -> Result<std::path::PathBuf, String> {
            let url = NSURL::fileURLWithPath(&NSString::from_str(path));
            let mut result = None;
            NSFileManager::defaultManager()
                .trashItemAtURL_resultingItemURL_error(&url, Some(&mut result))
                .map_err(|e| e.to_string())?;
            let result = result.ok_or("Trash did not return the moved item's location")?;
            let path = result.path().ok_or("Trash returned a non-file URL")?;
            Ok(std::path::PathBuf::from(path.to_string()))
        })
    }
}

// Each move has a private directory; the file has no .md extension, so the
// notes index cannot rediscover it. The directory stays in the note's tier.
#[cfg(any(test, not(target_os = "macos")))]
fn move_to_recovery(
    path: &std::path::Path,
    root: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let root_type = std::fs::symlink_metadata(root)
        .map_err(|e| e.to_string())?
        .file_type();
    if !root_type.is_dir() {
        return Err("Recovery location must be a real directory".into());
    }
    let dir = tempfile::Builder::new()
        .prefix("note-")
        .tempdir_in(root)
        .map_err(|e| e.to_string())?;
    let mut name = path
        .file_name()
        .ok_or("Note has no filename")?
        .to_os_string();
    name.push(".trashed");
    let dest = dir.path().join(name);
    std::fs::rename(path, &dest).map_err(|e| e.to_string())?;
    let _ = dir.keep();
    Ok(dest)
}

#[cfg(all(not(test), not(target_os = "macos")))]
impl NotesTrash for PlatformTrash {
    fn trash(&self, path: &std::path::Path) -> Result<std::path::PathBuf, String> {
        let parent = path.parent().ok_or("Note has no parent directory")?;
        move_to_recovery(path, &parent.join(".plexi-notes-trash"))
    }
}

#[cfg(test)]
pub(crate) struct FakeNotesTrash {
    dir: tempfile::TempDir,
    pub(crate) fail: bool,
}
#[cfg(test)]
impl FakeNotesTrash {
    pub(crate) fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            fail: false,
        }
    }
}
#[cfg(test)]
impl NotesTrash for FakeNotesTrash {
    fn trash(&self, path: &std::path::Path) -> Result<std::path::PathBuf, String> {
        if self.fail {
            return Err("injected trash failure".into());
        }
        move_to_recovery(path, self.dir.path())
    }
}
pub(crate) fn default_notes_trash() -> std::sync::Arc<dyn NotesTrash> {
    #[cfg(test)]
    {
        std::sync::Arc::new(FakeNotesTrash::new())
    }
    #[cfg(not(test))]
    {
        std::sync::Arc::new(PlatformTrash)
    }
}

impl PlexiApp {
    fn text_editor_path_for_pane(
        window: &crate::host::context::Window,
        pane_id: plexi_host_model::model::PaneId,
    ) -> Option<std::path::PathBuf> {
        let pane = window.panes.get(&pane_id)?;
        let view_pane = pane.as_view()?;
        if view_pane.runtime.type_id() != "text-editor" {
            return None;
        }
        view_pane.runtime.serialize_state().and_then(|state| {
            state
                .get("path")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
                .map(|path| note_path_identity(&path))
        })
    }

    pub(crate) fn find_open_text_editor_tile(
        &self,
        window_idx: usize,
        path: &std::path::Path,
    ) -> Option<(egui_tiles::TileId, plexi_host_model::model::PaneId)> {
        let window = self.windows.get(window_idx)?;
        let identity = note_path_identity(path);
        window.tree.tiles.iter().find_map(|(tile_id, tile)| {
            let egui_tiles::Tile::Pane(pane_id) = tile else {
                return None;
            };
            (Self::text_editor_path_for_pane(window, *pane_id).as_deref()
                == Some(identity.as_path()))
            .then_some((*tile_id, *pane_id))
        })
    }

    /// The pane holding `path` in any window, not just the active one. The
    /// command palette's note corpus spans every window, so activating an
    /// entry must be able to reach the pane that owns it — searching only the
    /// active window would open a second editor on an already-open note.
    pub(crate) fn find_open_text_editor_pane_any_window(
        &self,
        path: &std::path::Path,
    ) -> Option<plexi_host_model::model::PaneId> {
        (0..self.windows.len()).find_map(|idx| {
            self.find_open_text_editor_tile(idx, path)
                .map(|(_, pane)| pane)
        })
    }

    /// Indices into `notes_picker_entries` matching the current query, ranked:
    /// title substring, then title fuzzy, then full-text fuzzy, with
    /// [`crate::search::score_candidate`] breaking ties within each tier.
    /// Empty queries sort all visible tiers by modification time.
    pub(crate) fn notes_picker_filtered(&self) -> Vec<usize> {
        let query = self.notes_picker_query.trim().to_lowercase();
        let visible = |entry: &crate::notes::NotePickerEntry| {
            !self.notes_picker_current_project_only || entry.tier_label.is_none()
        };
        if query.is_empty() {
            let mut indices: Vec<_> = self
                .notes_picker_entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| visible(entry))
                .map(|(i, _)| i)
                .collect();
            indices.sort_by(|&a, &b| {
                self.notes_picker_entries[b].modified.cmp(&self.notes_picker_entries[a].modified)
                    .then_with(|| a.cmp(&b))
            });
            return indices;
        }
        let now = std::time::SystemTime::now();
        let mut ranked: Vec<(u8, i64, usize)> = self
            .notes_picker_entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| visible(entry))
            .filter_map(|(i, e)| {
                let title = e.title.to_lowercase();
                let candidate =
                    crate::search::CandidateInput::new(&e.title).with_secondary(&e.search_text);
                let score = crate::search::score_candidate(&query, &candidate, now)
                    .map(|m| m.total)
                    .unwrap_or(0);
                if title.contains(&query) {
                    Some((0u8, -score, i))
                } else if crate::notes::fuzzy_match(&query, &title) {
                    Some((1, -score, i))
                } else if crate::notes::fuzzy_match(&query, &e.search_text) {
                    Some((2, -score, i))
                } else {
                    None
                }
            })
            .collect();
        ranked.sort_by_key(|(rank, neg_score, i)| (*rank, *neg_score, *i));
        ranked.into_iter().map(|(_, _, i)| i).collect()
    }

    /// Resolve the selected row in the filtered view to an entry index.
    fn notes_picker_selected_entry(&self) -> Option<usize> {
        self.notes_picker_filtered()
            .get(self.notes_picker_selected)
            .copied()
    }

    /// Content of the selected note for the preview half. Never touches the
    /// file on the calling (UI) thread: a cached body shows at once, and the
    /// stat (once per picker open) and any read run on a worker whose result
    /// `App::logic` swaps in. `None` means the first read has not landed yet.
    pub(crate) fn notes_picker_preview_text(&mut self) -> Option<std::sync::Arc<str>> {
        let selected = self
            .notes_picker_selected_entry()
            .map(|idx| &self.notes_picker_entries[idx].path);
        if self
            .notes_picker_preview_job
            .as_ref()
            .is_some_and(|job| Some(&job.path) != selected)
        {
            self.notes_picker_preview_job = None;
        }
        let path = selected?;
        let cached = self
            .notes_picker_preview
            .as_ref()
            .filter(|cached| &cached.path == path);
        let text = cached.map(|cached| cached.text.clone());
        if cached.is_some_and(|cached| cached.checked) {
            return text;
        }
        let known = cached.and_then(|cached| cached.stamp);
        if self.notes_picker_preview_job.is_none() {
            self.request_note_preview(path.clone(), known);
        }
        text
    }

    fn ensure_notes_preview_loader(&mut self) -> Result<&PreviewLoader, String> {
        match &mut self.notes_picker_preview_loader {
            Some(loader) => Ok(loader),
            slot @ None => Ok(slot.insert(PreviewLoader::spawn(self.ui_wake.clone())?)),
        }
    }

    fn request_note_preview(&mut self, path: std::path::PathBuf, known: Option<NoteStamp>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let interest = std::sync::Arc::new(());
        let token = std::sync::Arc::downgrade(&interest);
        let worker_path = path.clone();
        let queued = self.ensure_notes_preview_loader().and_then(|loader| {
            loader.load_note(move || {
                load_preview(&worker_path, known, || token.strong_count() != 0)
                    .is_some_and(|load| tx.send(load).is_ok())
            })
        });
        match queued {
            Ok(()) => {
                self.notes_picker_preview_job = Some(NotePreviewJob {
                    path,
                    rx,
                    _interest: interest,
                })
            }
            Err(e) => {
                log::warn!("notes_picker: could not start the preview read for {path:?}: {e}");
                self.notes_picker_preview_loader = None;
                self.notes_picker_preview = Some(NotePreview {
                    path,
                    stamp: None,
                    text: format!("Could not read note: {e}").into(),
                    checked: true,
                });
            }
        }
    }

    /// Swap in a finished background preview load. Called from `App::logic`.
    pub(crate) fn drain_notes_preview_read(&mut self) {
        let received = {
            let Some(job) = self.notes_picker_preview_job.as_ref() else {
                return;
            };
            job.rx.try_recv()
        };
        let load = match received {
            Ok(load) => load,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                if let Some(job) = self.notes_picker_preview_job.take() {
                    log::warn!(
                        "notes_picker: preview worker for {:?} stopped without a result",
                        job.path
                    );
                }
                return;
            }
        };
        let Some(job) = self.notes_picker_preview_job.take() else {
            return;
        };
        if self
            .notes_picker_selected_entry()
            .is_none_or(|idx| self.notes_picker_entries[idx].path != job.path)
        {
            return;
        }
        let cached = self
            .notes_picker_preview
            .as_mut()
            .filter(|cached| cached.path == job.path);
        match (load, cached) {
            (PreviewLoad::Unchanged, Some(cached)) => cached.checked = true,
            (PreviewLoad::Unchanged, None) => {
                // The cache moved to another note meanwhile; nothing to confirm.
            }
            (PreviewLoad::Fresh { stamp, text }, cached) => {
                if cached.is_some() {
                    log::info!(
                        "notes_picker: cached preview of {:?} was stale; swapped in the current body",
                        job.path
                    );
                }
                self.notes_picker_preview = Some(NotePreview {
                    path: job.path,
                    stamp,
                    text,
                    checked: true,
                });
            }
        }
    }

    /// The note may be edited while the picker is away; make the next preview
    /// read stat it before reusing the cached text.
    pub(crate) fn notes_picker_preview_needs_check(&mut self) {
        self.notes_picker_preview_job = None;
        if let Some(cached) = self.notes_picker_preview.as_mut() {
            cached.checked = false;
        }
    }

    /// Dismiss the notes picker overlay and restore focus to the originating pane.
    pub(crate) fn close_notes_picker(&mut self) {
        log::info!("notes_picker: closed");
        self.notes_picker_status = None;
        self.notes_picker_last_drawn_selected = None;
        self.notes_picker_preview_needs_check();
        self.pop_focus_layer(&FocusKind::NotesPicker);
    }

    /// Flush any pending copied note contents to egui's clipboard output.
    pub(crate) fn notes_picker_flush_copy(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.notes_picker_copy_unsent) {
            if let Some(text) = &self.notes_picker_last_copied {
                ctx.copy_text(text.clone());
            }
        }
    }

    /// Cmd+C / Cmd+X: after the in-memory refusals (no selection, a cut of a
    /// note whose pane has unsaved edits) the picker closes in this frame and
    /// the read, clipboard write and (for cut) trash finish in the background.
    fn notes_picker_clip_selected(&mut self, kind: ClipKind) {
        let Some(index) = self.notes_picker_selected_entry() else {
            return;
        };
        let entry = self.notes_picker_entries[index].clone();
        if kind == ClipKind::Cut
            && self.notes_picker_refuse_if_dirty(&entry.path, &entry.title, true)
        {
            return;
        }
        let verb = kind.verb();
        log::info!("notes_picker: {verb} requested for {:?}", entry.path);
        let path = entry.path.clone();
        match self.notes_clip_spawn(move || ClipStep::Read(read_note_body(&path))) {
            Ok(rx) => {
                let context_root = self.router.active().root.clone();
                self.notes_clip_jobs.push(NotesClipJob {
                    kind,
                    entry,
                    index,
                    context_root,
                    closed_editor: false,
                    rx,
                });
                self.close_notes_picker();
            }
            Err(e) => {
                log::warn!(
                    "notes_picker: could not start the {verb} worker for {:?}: {e}",
                    entry.path
                );
                self.notes_picker_status = Some(format!(
                    "Can't {verb} \u{201c}{}\u{201d}: could not start the background copy ({e}).",
                    entry.title
                ));
            }
        }
    }

    /// Run one step of a copy or cut on a worker thread. The result wakes the
    /// UI and is applied by [`Self::drain_notes_clip_jobs`] in `App::logic`.
    fn notes_clip_spawn(
        &self,
        work: impl FnOnce() -> ClipStep + Send + 'static,
    ) -> std::io::Result<std::sync::mpsc::Receiver<ClipStep>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = std::sync::Arc::clone(&self.ui_wake);
        std::thread::Builder::new()
            .name("notes-clip".to_string())
            .spawn(move || {
                if tx.send(work()).is_err() {
                    log::warn!("notes_picker: clip result dropped; the host stopped waiting");
                }
                wake.wake("notes_clip");
            })?;
        Ok(rx)
    }

    /// Apply finished background copy and cut steps. Called from `App::logic`,
    /// so an occluded window still completes a cut it started.
    pub(crate) fn drain_notes_clip_jobs(&mut self, ctx: &egui::Context) {
        if self.notes_clip_jobs.is_empty() {
            return;
        }
        for job in std::mem::take(&mut self.notes_clip_jobs) {
            // Bind the result first so the receiver borrow ends before `job` moves.
            let received = job.rx.try_recv();
            match received {
                Ok(step) => self.notes_clip_apply(ctx, job, step),
                Err(std::sync::mpsc::TryRecvError::Empty) => self.notes_clip_jobs.push(job),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let verb = job.kind.verb();
                    log::warn!(
                        "notes_picker: {verb} worker for {:?} stopped without a result",
                        job.entry.path
                    );
                    self.notes_picker_show_notice(format!(
                        "Can't {verb} \u{201c}{}\u{201d}: the background task stopped.",
                        job.entry.title
                    ));
                }
            }
        }
    }

    fn notes_clip_apply(&mut self, ctx: &egui::Context, job: NotesClipJob, step: ClipStep) {
        let verb = job.kind.verb();
        match step {
            ClipStep::Read(Err(e)) => {
                log::info!(
                    "notes_picker: {verb} failed reading {:?}: {e}",
                    job.entry.path
                );
                self.notes_picker_show_notice(format!(
                    "Can't {verb} \u{201c}{}\u{201d}: {e}.",
                    job.entry.title
                ));
            }
            ClipStep::Read(Ok(body)) => {
                log::info!(
                    "notes_picker: copied {} byte(s) from {:?}",
                    body.len(),
                    job.entry.path
                );
                self.notes_picker_last_copied = Some(body);
                self.notes_picker_copy_unsent = true;
                self.notes_picker_flush_copy(ctx);
                if job.kind == ClipKind::Cut {
                    self.notes_cut_start_trash(job);
                }
            }
            ClipStep::Trashed(Err(e)) => {
                log::info!(
                    "notes_picker: cut copied {:?} but trash failed: {e}",
                    job.entry.path
                );
                self.notes_picker_show_notice(format!(
                    "Copied \u{201c}{}\u{201d}, but could not move it to Trash: {e}.",
                    job.entry.title
                ));
            }
            ClipStep::Trashed(Ok(trashed_path)) => {
                log::info!(
                    "notes_picker: cut trashed {:?} to {:?}",
                    job.entry.path,
                    trashed_path
                );
                self.notes_picker_record_trashed(DeletedNote {
                    entry: job.entry,
                    index: job.index,
                    trashed_path,
                    context_root: job.context_root,
                    at: std::time::Instant::now(),
                    closed_editor: job.closed_editor,
                });
            }
        }
    }

    /// Second half of a cut, once the body is on the clipboard: close the
    /// note's (clean) editor panes so none can write it back, then trash it
    /// off the UI thread. The clipboard already holds the body, so no failure
    /// here can lose the note.
    fn notes_cut_start_trash(&mut self, mut job: NotesClipJob) {
        let path = job.entry.path.clone();
        if self.open_text_editor_pane_is_dirty(&path) {
            log::info!(
                "notes_picker: cut of {path:?} copied but not trashed; its pane gained unsaved edits"
            );
            self.notes_picker_show_notice(format!(
                "Copied \u{201c}{}\u{201d}; not moved to Trash because its pane has unsaved edits.",
                job.entry.title
            ));
            return;
        }
        match self.notes_close_editor_panes(&path) {
            Ok(closed) => job.closed_editor = closed,
            Err(reason) => {
                self.notes_picker_show_notice(format!(
                    "Copied \u{201c}{}\u{201d}, but could not move it to Trash: {reason}",
                    job.entry.title
                ));
                return;
            }
        }
        let trash = std::sync::Arc::clone(&self.notes_trash);
        match self.notes_clip_spawn(move || ClipStep::Trashed(trash.trash(&path))) {
            Ok(rx) => {
                job.rx = rx;
                self.notes_clip_jobs.push(job);
            }
            Err(e) => {
                log::warn!(
                    "notes_picker: could not start the trash worker for {:?}: {e}",
                    job.entry.path
                );
                self.notes_picker_show_notice(format!(
                    "Copied \u{201c}{}\u{201d}, but could not move it to Trash: {e}.",
                    job.entry.title
                ));
            }
        }
    }

    /// A toast for an outcome the user must see after the picker is gone.
    fn notes_picker_show_notice(&mut self, message: String) {
        self.notes_picker_notice = Some((message, std::time::Instant::now()));
    }

    /// Whether the open text-editor pane for `path` (if any) has unsaved edits.
    pub(crate) fn open_text_editor_pane_is_dirty(&self, path: &std::path::Path) -> bool {
        let identity = note_path_identity(path);
        self.windows.iter().any(|window| {
            window.panes.iter().any(|(&pane_id, pane)| {
                Self::text_editor_path_for_pane(window, pane_id).as_deref()
                    == Some(identity.as_path())
                    && pane
                        .as_view()
                        .and_then(|app| app.runtime.editor_buffer())
                        .is_some_and(|buffer| buffer.dirty)
            })
        })
    }

    fn notes_picker_refuse_if_dirty(
        &mut self,
        path: &std::path::Path,
        title: &str,
        cut: bool,
    ) -> bool {
        if !self.open_text_editor_pane_is_dirty(path) {
            return false;
        }
        let verb = if cut { "cut" } else { "delete" };
        let msg = format!(
            "Can't {verb} \u{201c}{title}\u{201d}: its pane has unsaved edits. Save or close it first."
        );
        log::info!(
            "notes_picker: refusing {verb} of {path:?} — open editor pane has unsaved edits"
        );
        self.notes_picker_status = Some(msg);
        true
    }

    fn notes_picker_request_delete(&mut self) {
        let Some(idx) = self.notes_picker_selected_entry() else {
            return;
        };
        let entry = &self.notes_picker_entries[idx];
        let (path, title) = (entry.path.clone(), entry.title.clone());
        if !self.notes_picker_refuse_if_dirty(&path, &title, false) {
            self.notes_picker_delete_entry(idx);
        }
    }

    pub(crate) fn notes_picker_delete_entry(&mut self, entry_idx: usize) -> bool {
        let Some(entry) = self.notes_picker_entries.get(entry_idx).cloned() else {
            return false;
        };
        if self.notes_picker_refuse_if_dirty(&entry.path, &entry.title, false) {
            return false;
        }
        let context_root = self.router.active().root.clone();
        let closed_editor = match self.notes_close_editor_panes(&entry.path) {
            Ok(closed) => closed,
            Err(reason) => {
                self.notes_picker_status = Some(format!("Can't delete: {reason}"));
                return false;
            }
        };
        let trashed_path = match self.notes_trash.trash(&entry.path) {
            Ok(path) => path,
            Err(e) => {
                log::info!("notes_picker: trash failed for {:?}: {e}", entry.path);
                self.notes_picker_status = Some(format!("Can't delete “{}”: {e}.", entry.title));
                return false;
            }
        };
        log::info!(
            "notes_picker: trashed {:?} to {:?}",
            entry.path,
            trashed_path
        );
        self.notes_picker_record_trashed(DeletedNote {
            entry,
            index: entry_idx,
            trashed_path,
            context_root,
            at: std::time::Instant::now(),
            closed_editor,
        });
        true
    }

    /// Close every editor pane holding `path` so none can write the note back
    /// after it moves. `Ok` says whether any pane was closed; `Err` says why
    /// the trash must not proceed.
    fn notes_close_editor_panes(&mut self, path: &std::path::Path) -> Result<bool, String> {
        let closed_editor = self.find_open_text_editor_pane_any_window(path).is_some();
        while let Some(pane_id) = self.find_open_text_editor_pane_any_window(path) {
            self.close_pane_by_id(pane_id);
            if self.find_open_text_editor_pane_any_window(path) == Some(pane_id) {
                log::info!("notes_picker: trash failed; editor pane {pane_id} did not close");
                return Err("the editor pane could not close.".into());
            }
        }
        Ok(closed_editor)
    }

    /// Book a note that is now in Trash: drop its row (wherever it sits now,
    /// since a background cut may land after the list changed) and arm undo.
    fn notes_picker_record_trashed(&mut self, mut deleted: DeletedNote) {
        if let Some(pos) = self
            .notes_picker_entries
            .iter()
            .position(|entry| entry.path == deleted.entry.path)
        {
            self.notes_picker_entries.remove(pos);
            deleted.index = pos;
        }
        self.notes_picker_notice = None;
        self.notes_picker_undo = Some(deleted);
        self.notes_picker_preview = None;
        let visible = self.notes_picker_filtered().len();
        self.notes_picker_selected = self.notes_picker_selected.min(visible.saturating_sub(1));
        self.notes_picker_shown_paths = self
            .notes_picker_entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        self.invalidate_notes_index();
    }

    pub(crate) fn notes_picker_undo_delete(&mut self) {
        let Some(mut deleted) = self.notes_picker_undo.take() else {
            return;
        };
        // Linking refuses to overwrite a newly created file at the original path.
        let result = std::fs::hard_link(&deleted.trashed_path, &deleted.entry.path);
        if let Err(e) = result {
            log::info!(
                "notes_picker: undo failed for {:?}: {e}",
                deleted.entry.path
            );
            self.notes_picker_status = Some(format!(
                "Can't undo delete of “{}”: {e}.",
                deleted.entry.title
            ));
            deleted.at = std::time::Instant::now();
            self.notes_picker_undo = Some(deleted);
            return;
        }
        if let Err(e) = std::fs::remove_file(&deleted.trashed_path) {
            log::info!(
                "notes_picker: restored but could not remove trash link {:?}: {e}",
                deleted.trashed_path
            );
        }
        log::info!("notes_picker: restored {:?}", deleted.entry.path);
        let title = deleted.entry.title.clone();
        if self.router.active().root == deleted.context_root {
            let idx = deleted.index.min(self.notes_picker_entries.len());
            self.notes_picker_entries.insert(idx, deleted.entry);
            self.notes_picker_shown_paths = self
                .notes_picker_entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect();
            self.notes_picker_preview = None;
        }
        self.invalidate_notes_index();
        let message = if deleted.closed_editor {
            format!("Restored: {title}; its editor was closed.")
        } else {
            format!("Restored: {title}")
        };
        self.notes_picker_status = None;
        self.notes_picker_notice = Some((message, std::time::Instant::now()));
    }

    /// Drop the undo record and the notice once their toasts have dwelt, so
    /// Cmd+Z and the toast always agree on what is undoable. Runs from
    /// `App::logic`, so a hidden window still expires them.
    pub(crate) fn expire_notes_toasts(&mut self) {
        let undo_expired = self
            .notes_picker_undo
            .as_ref()
            .is_some_and(|deleted| deleted.at.elapsed() >= style::TOAST_DWELL_UNDO);
        if undo_expired {
            if let Some(deleted) = self.notes_picker_undo.take() {
                log::info!(
                    "notes_picker: undo window for {:?} expired after {:?}; the note stays in Trash",
                    deleted.entry.path,
                    style::TOAST_DWELL_UNDO
                );
            }
        }
        if self
            .notes_picker_notice
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= style::TOAST_DWELL_NOTICE)
        {
            self.notes_picker_notice = None;
        }
    }

    // layout-gap: no layout-report matrix yet
    pub(crate) fn draw_notes_delete_toast(&mut self, ctx: &egui::Context) {
        // A pending undo stays visible and clickable for its whole dwell. A
        // notice (a restore, or a background copy or cut that failed after the
        // picker closed) stacks above it rather than hiding it.
        let mut undo_height = None;
        if let Some(deleted) = self.notes_picker_undo.as_ref() {
            let remaining = style::TOAST_DWELL_UNDO.saturating_sub(deleted.at.elapsed());
            if !remaining.is_zero() {
                let caption = format!("Deleted {}", deleted.entry.title);
                let undo_error = self
                    .notes_picker_status
                    .as_deref()
                    .filter(|status| status.starts_with("Can't undo"));
                let colors = self.colors;
                let response = crate::ui::toast::ToastShell::bottom("notes_delete_toast")
                    .offset(egui::vec2(0.0, -style::SPACE_SM))
                    .action(ctx, &colors, &caption, "Undo", undo_error);
                #[cfg(test)]
                ctx.data_mut(|data| {
                    data.insert_temp(egui::Id::new("notes_delete_undo_rect"), response.rect)
                });
                undo_height = Some(response.rect.height());
                if response.clicked() {
                    self.notes_picker_undo_delete();
                }
                ctx.request_repaint_after(
                    remaining + std::time::Duration::from_secs_f32(ctx.input(|i| i.predicted_dt)),
                );
            }
        }
        if let Some((message, at)) = &self.notes_picker_notice {
            let remaining = style::TOAST_DWELL_NOTICE.saturating_sub(at.elapsed());
            if !remaining.is_zero() {
                let mut shell = crate::ui::toast::ToastShell::bottom("notes_delete_notice");
                if let Some(height) = undo_height {
                    shell = shell.offset(egui::vec2(0.0, -(height + 2.0 * style::SPACE_SM)));
                }
                shell.show(ctx, &self.colors, |ui| {
                    crate::ui::toast::toast_caption(ui, message, &self.colors);
                });
                ctx.request_repaint_after(
                    remaining + std::time::Duration::from_secs_f32(ctx.input(|i| i.predicted_dt)),
                );
            }
        }
    }

    pub(crate) fn notes_picker_handle_key(
        &mut self,
        input: &mut crate::app::input_router::PlexiInput,
    ) {
        // Normal host bindings are suppressed while an overlay owns input. The
        // picker must claim its configured invocation chord itself.
        let (modifiers, key) = self.key_bindings.open_notes_picker;
        if input.consume_key_no_repeat(modifiers, key) {
            self.claimed_host_key_releases.insert(key);
            self.close_notes_picker();
            return;
        }
        // A held invocation chord must not immediately close the picker that
        // its first press opened, nor leak repeat events to the focused pane.
        if input.consume_key(modifiers, key) {
            self.claimed_host_key_releases.insert(key);
            return;
        }
        let visible = self.notes_picker_filtered().len();

        if input.events().iter().any(|e| {
            matches!(
                e,
                egui::Event::Key { pressed: true, .. }
                    | egui::Event::Text(_)
                    | egui::Event::Paste(_)
                    | egui::Event::Copy
                    | egui::Event::Cut
            )
        }) {
            self.notes_picker_status = None;
        }

        #[derive(Clone, Copy)]
        enum PickerKey {
            Copy,
            Cut,
            Escape,
            Down,
            Up,
            Enter,
            Delete(egui::Key),
            Undo,
            OpenNew,
            ToggleProject,
        }

        let action = if input.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
            Some(PickerKey::Escape)
        } else if input.consume_key_no_repeat(egui::Modifiers::NONE, egui::Key::Tab) {
            Some(PickerKey::ToggleProject)
        } else if input.consume_key(egui::Modifiers::NONE, egui::Key::Enter) {
            Some(PickerKey::Enter)
        } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
            || input.consume_key(egui::Modifiers::COMMAND, egui::Key::J)
        {
            Some(PickerKey::Down)
        } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)
            || input.consume_key(egui::Modifiers::COMMAND, egui::Key::K)
        {
            Some(PickerKey::Up)
        } else if input.consume_key(egui::Modifiers::COMMAND, egui::Key::S) {
            Some(PickerKey::OpenNew)
        } else if input.consume_key(egui::Modifiers::COMMAND, egui::Key::Backspace) {
            Some(PickerKey::Delete(egui::Key::Backspace))
        } else if input.consume_key(egui::Modifiers::COMMAND, egui::Key::Delete) {
            Some(PickerKey::Delete(egui::Key::Delete))
        } else if input.consume_key(egui::Modifiers::COMMAND, egui::Key::Z) {
            Some(PickerKey::Undo)
        } else if input.consume_copy() {
            Some(PickerKey::Copy)
        } else if input.consume_cut() {
            Some(PickerKey::Cut)
        } else {
            None
        };
        match action {
            Some(PickerKey::Escape) => {
                if self.notes_picker_query.is_empty() {
                    self.close_notes_picker();
                } else {
                    self.notes_picker_query.clear();
                    self.notes_picker_selected = 0;
                    self.notes_picker_last_drawn_selected = None;
                }
            }
            Some(PickerKey::Down) => {
                if visible > 0 {
                    let prev = self.notes_picker_selected;
                    self.notes_picker_selected = (self.notes_picker_selected + 1).min(visible - 1);
                    if self.notes_picker_selected != prev {
                        log::info!(
                            "notes_picker: selection down {} -> {}",
                            prev,
                            self.notes_picker_selected
                        );
                    }
                }
            }
            Some(PickerKey::Up) => {
                let prev = self.notes_picker_selected;
                self.notes_picker_selected = self.notes_picker_selected.saturating_sub(1);
                if self.notes_picker_selected != prev {
                    log::info!(
                        "notes_picker: selection up {} -> {}",
                        prev,
                        self.notes_picker_selected
                    );
                }
            }
            Some(PickerKey::ToggleProject) => {
                self.claimed_host_key_releases.insert(egui::Key::Tab);
                self.notes_picker_set_current_project_only(!self.notes_picker_current_project_only);
            }
            Some(PickerKey::Enter) => self.notes_picker_open_selected(),
            Some(PickerKey::Delete(key)) => {
                self.claimed_host_key_releases.insert(key);
                self.notes_picker_request_delete();
            }
            Some(PickerKey::Undo) => self.notes_picker_undo_delete(),
            Some(PickerKey::Copy) => self.notes_picker_clip_selected(ClipKind::Copy),
            Some(PickerKey::Cut) => self.notes_picker_clip_selected(ClipKind::Cut),
            Some(PickerKey::OpenNew) => self.notes_picker_open_in_new(),
            None => {}
        }
    }

    fn notes_picker_set_current_project_only(&mut self, current_project_only: bool) {
        self.notes_picker_current_project_only = current_project_only;
        self.notes_picker_selected = 0;
        self.notes_picker_last_drawn_selected = None;
        log::info!("notes_picker: current_project_only={current_project_only}");
    }

    fn notes_picker_open_selected(&mut self) {
        self.notes_picker_status = None;
        let Some(entry_idx) = self.notes_picker_selected_entry() else {
            return;
        };
        let path = self.notes_picker_entries[entry_idx].path.clone();
        let active = self.active_window;
        if let Some((existing_tile_id, existing_pane_id)) =
            self.find_open_text_editor_tile(active, &path)
        {
            log::info!("notes_picker: already open in pane {existing_pane_id}, focusing");
            self.set_window_focused_pane(active, existing_tile_id);
            emit_note_opened(&path, Some(&self.router.active().root));
            self.close_notes_picker();
            return;
        }
        // Reuse the focused pane only when it's already a text-editor;
        // terminals and other plugins get a new pane instead.
        let focused_editor = self.windows[active].focused_pane.and_then(|tile_id| {
            match self.windows[active].tree.tiles.get(tile_id) {
                Some(egui_tiles::Tile::Pane(id)) => {
                    Self::text_editor_path_for_pane(&self.windows[active], *id).map(|_| *id)
                }
                _ => None,
            }
        });
        match focused_editor {
            Some(pane_id) => {
                let state = serde_json::json!({ "path": path.to_string_lossy() });
                if let Some(crate::host::pane::Pane::View(view_pane)) =
                    self.windows[active].panes.get_mut(&pane_id)
                {
                    if let crate::host::pane::ViewRuntime::Builtin(app) = &mut view_pane.runtime {
                        log::info!("notes_picker: opening {:?} in focused pane", path);
                        app.restore_state(&state);
                        emit_note_opened(&path, Some(&self.router.active().root));
                    }
                }
                self.close_notes_picker();
            }
            None => {
                log::info!(
                    "notes_picker: focused pane is not a text-editor — opening {:?} in new pane",
                    path
                );
                self.notes_picker_open_in_new();
            }
        }
    }

    fn notes_picker_open_in_new(&mut self) {
        self.notes_picker_status = None;
        let Some(entry_idx) = self.notes_picker_selected_entry() else {
            return;
        };
        let path = self.notes_picker_entries[entry_idx].path.clone();
        let path_str = path.display().to_string();
        log::info!("notes_picker: opening {:?} in new text-editor pane", path);
        let context_root = self.router.active().root.clone();
        if self
            .launch_view_by_id_with_layout("text-editor", None, &[path_str], None)
            .is_ok()
        {
            emit_note_opened(&path, Some(&context_root));
        }
        self.close_notes_picker();
    }

    // layout-gap: no layout-report matrix yet
    pub(crate) fn draw_notes_picker(&mut self, ctx: &egui::Context) {
        let colors = self.colors;
        let filtered = self.notes_picker_filtered();
        let now = chrono::Local::now();
        let selected = self.notes_picker_selected;
        let selection_changed = self.notes_picker_last_drawn_selected != Some(selected);
        if self
            .notes_picker_last_drawn_selected
            .is_some_and(|prev| prev != selected)
        {
            self.notes_picker_status = None;
        }
        let total = self.notes_picker_entries.len();
        let preview = self.notes_picker_preview_text();
        let status = self.notes_picker_status.clone();
        self.notes_picker_flush_copy(ctx);

        let open_cell = std::cell::Cell::new(None::<usize>);
        let mut scope = None;
        let switcher = ScopeSwitcher::new(
            NOTES_PICKER_SCOPES,
            usize::from(self.notes_picker_current_project_only),
        );
        let next_scope = switcher.next_label();

        let mut query = self.notes_picker_query.clone();

        // The list and preview take the usable share of the canvas after the
        // modal's search, status, and shortcut chrome. The earlier nested
        // 0.8 cap applied the margin twice, leaving a dead band at high UI
        // scales and clipping the scroll area's final row.
        let list_max_h = (ctx.content_rect().height() * style::NOTES_PICKER_MODAL_HEIGHT_FRACTION
            - style::NOTES_PICKER_BODY_CHROME_HEIGHT)
            .max(style::LIST_ROW_H * 2.0);

        // Never wider than the window; below the compact modal width the
        // preview half is dropped and the list takes the whole modal.
        let modal_width = style::MODAL_WIDTH_NOTES_PICKER
            .min((ctx.content_rect().width() - style::SPACE_XL * 2.0).max(0.0));
        let show_preview = modal_width >= style::MODAL_WIDTH_MD;

        let modal_response = ModalShell::centered("notes_picker")
            .own_scroll()
            .title("Notes")
            .width(modal_width)
            .escape(true)
            .show(ctx, &colors, |ui| {
                let te_id = egui::Id::new("notes_picker_search");
                let field = TextField::singleline(te_id, "Search notes…")
                    .surface(crate::ui::focus::SurfaceKey::Overlay(
                        crate::app::input_owner::OverlaySurface::Layer(
                            crate::app::FocusKind::NotesPicker,
                        ),
                    ))
                    .end_inset(switcher.end_inset(ui))
                    .log_name("notes_picker_search")
                    .show(ui, &mut query, &colors);
                scope = switcher.show(ui, field.rect, &colors);
                ui.add_space(style::SPACE_SM);

                if total == 0 {
                    ui.label(
                        egui::RichText::new(
                            "No notes yet. Press \u{2318}+Shift+Space to create one.",
                        )
                        .size(style::TEXT_HINT)
                        .color(colors.text_dim),
                    );
                    return;
                }
                if filtered.is_empty() {
                    ui.label(
                        egui::RichText::new("No matching notes.")
                            .size(style::TEXT_HINT)
                            .color(colors.text_dim),
                    );
                    return;
                }

                let list_width = if show_preview {
                    ((ui.available_width() - style::SPACE_MD) * style::NOTES_PICKER_LIST_FRACTION)
                        .floor()
                } else {
                    ui.available_width()
                };
                let preview_width = ui.available_width() - list_width - style::SPACE_MD;
                let halves = egui::UiBuilder::new()
                    .id_salt("notes_picker_halves")
                    .layout(egui::Layout::left_to_right(egui::Align::Min));
                ui.scope_builder(halves, |ui| {
                    // A modal Area offers unbounded height; without this cap the
                    // vertical separator and preview stretch past the window.
                    ui.set_max_height(list_max_h);
                    ui.spacing_mut().item_spacing.x = style::SPACE_MD;
                    let list_half = egui::UiBuilder::new()
                        .id_salt("notes_picker_list_half")
                        .layout(egui::Layout::top_down(egui::Align::Min));
                    ui.scope_builder(list_half, |ui| {
                        ui.set_width(list_width);
                        egui::ScrollArea::vertical()
                            // animated(false): required by scroll_row_into_view — see src/ui/list.rs.
                            .animated(false)
                            .id_salt("notes_picker_list")
                            .max_height(list_max_h)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = style::SPACE_SM;
                                let root = &self.router.active().root;
                                let global_notes = crate::notes::global_notes_dir();
                                // Distinct chip labels: the chip lane reserves the
                                // widest, so every age shares one right edge.
                                let chip_labels: Vec<&str> = filtered
                                    .iter()
                                    .map(|&i| {
                                        notes_picker_chip_label(
                                            &self.notes_picker_entries[i],
                                            root,
                                            &global_notes,
                                        )
                                    })
                                    .collect::<std::collections::BTreeSet<_>>()
                                    .into_iter()
                                    .collect();
                                for (row, &entry_idx) in filtered.iter().enumerate() {
                                    let entry = &self.notes_picker_entries[entry_idx];
                                    let is_selected = row == selected;
                                    let secondary = if entry.preview == entry.title {
                                        String::new()
                                    } else {
                                        entry.preview.chars().take(50).collect()
                                    };
                                    let chip =
                                        notes_picker_chip_label(entry, root, &global_notes);
                                    let age =
                                        note_age_label(entry.modified, &now).unwrap_or_default();
                                    let row_response = ListRow::new(&entry.title)
                                        .meta(&age)
                                        .meta_reserve(NOTE_AGE_COLUMN_SAMPLE)
                                        .metadata_chips(std::slice::from_ref(&chip))
                                        .metadata_reserve(&chip_labels)
                                        .secondary(&secondary)
                                        .selected(is_selected)
                                        .show(ui, &colors);
                                    if is_selected {
                                        row_response.scroll_into_view(ui, selection_changed);
                                    }
                                    if row_response.row_clicked() {
                                        open_cell.set(Some(row));
                                    }
                                }
                            });
                    });
                    if show_preview {
                        let preview_half = egui::UiBuilder::new()
                            .id_salt("notes_picker_preview_half")
                            .layout(egui::Layout::top_down(egui::Align::Min));
                        ui.scope_builder(preview_half, |ui| {
                            ui.set_width(preview_width);
                            let font_id = egui::FontId::monospace(self.default_font_size);
                            egui::Frame::new()
                                .fill(colors.bg_active)
                                .stroke(style::hairline_border(colors.border))
                                .corner_radius(style::RADIUS_MD)
                                .inner_margin(egui::Margin::symmetric(12, 10))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.set_min_height((list_max_h - 20.0).max(60.0));
                                    egui::ScrollArea::vertical()
                                        .id_salt("notes_picker_preview")
                                        .max_height((list_max_h - 20.0).max(60.0))
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            // `None`: the first read is still in flight
                                            // (a frame or two); paint nothing rather
                                            // than a false "Empty note".
                                            match preview.as_deref() {
                                                None => {}
                                                Some(body) if body.trim().is_empty() => {
                                                    ui.label(
                                                        egui::RichText::new("Empty note")
                                                            .font(font_id.clone())
                                                            .color(colors.text_dim),
                                                    );
                                                }
                                                Some(body) => {
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(body)
                                                                .font(font_id.clone())
                                                                .color(colors.text_primary),
                                                        )
                                                        .wrap(),
                                                    );
                                                }
                                            }
                                        });
                                });
                        });
                    }
                });

                ui.add_space(style::SPACE_SM);
                let status_message = status.clone();
                let (status_rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), style::NOTES_PICKER_STATUS_HEIGHT),
                    egui::Sense::hover(),
                );
                if let Some(msg) = status_message {
                    let mut status_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(status_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    status_ui.set_clip_rect(status_rect.intersect(ui.clip_rect()));
                    let mut job = egui::text::LayoutJob::single_section(
                        msg,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(style::TEXT_CAPTION),
                            color: colors.danger,
                            ..Default::default()
                        },
                    );
                    job.wrap = egui::text::TextWrapping {
                        max_width: status_rect.width(),
                        max_rows: 2,
                        break_anywhere: false,
                        overflow_character: Some('\u{2026}'),
                    };
                    status_ui.add(egui::Label::new(job));
                }
                ui.add_space(style::SPACE_XS);
                HintBar::new(&[
                    HintGroup::new(&["\u{2191}", "\u{2193}"], "navigate"),
                    ScopeSwitcher::tab_hint(&next_scope),
                    HintGroup::new(&["\u{21b5}"], "open"),
                    HintGroup::new(&["\u{2318}C"], "copy"),
                    HintGroup::new(&["\u{2318}X"], "cut"),
                    HintGroup::new(&["\u{2318}\u{232b}"], "delete"),
                    HintGroup::new(&["esc"], "close"),
                ])
                .show(ui, &colors);
            });

        let query_changed = self.notes_picker_apply_query(query);

        if let Some(row) = open_cell.get() {
            self.notes_picker_selected = row;
            self.notes_picker_status = None;
            self.notes_picker_open_selected();
        }

        // A query can reset the selection after its old row was rendered. Keep
        // the reset through the next frame so the selected first result is
        // scrolled into view instead of inheriting a deliberate wheel offset
        // from the prior result set.
        if let Some(scope) = scope {
            self.notes_picker_set_current_project_only(scope == 1);
            ctx.request_repaint();
        } else if !query_changed {
            self.notes_picker_last_drawn_selected = Some(selected);
        }

        // Dismiss on click outside the modal (processed after picker Area so it
        // doesn't fire when clicking inside the modal itself).
        if modal_response.dismissed {
            self.close_notes_picker();
        }
    }

    /// Applies a search query after its frame has painted. Reset the selection
    /// scroll marker with it so the next frame cannot retain a wheel offset
    /// belonging to the previous result set.
    fn notes_picker_apply_query(&mut self, query: String) -> bool {
        if query == self.notes_picker_query {
            return false;
        }
        self.notes_picker_query = query;
        self.notes_picker_selected = 0;
        self.notes_picker_last_drawn_selected = None;
        self.notes_picker_status = None;
        true
    }
}

fn emit_note_opened(path: &std::path::Path, context_root: Option<&std::path::Path>) {
    crate::host::event_log::emit_scoped(
        crate::host::event_log::HostEvent::NoteOpened {
            path: path.display().to_string(),
            timestamp: crate::host::event_log::now_timestamp(),
        },
        context_root,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::permissions::PluginPermissions;
    use crate::host::pane::{Pane, ViewPane, ViewRuntime};
    use crate::notes::NotePickerEntry;

    impl NotesClipJob {
        /// Hold the real worker result until the harness has staged the race.
        pub(crate) fn hold_read(&mut self) -> impl FnOnce() + 'static {
            let timeout = crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
            let step = self.rx.recv_timeout(timeout).expect("cut read");
            assert!(matches!(step, ClipStep::Read(Ok(_))));
            let (tx, rx) = std::sync::mpsc::channel();
            self.rx = rx;
            move || tx.send(step).expect("pending cut dropped")
        }
    }

    fn picker_entry(path: std::path::PathBuf, preview: &str) -> NotePickerEntry {
        NotePickerEntry {
            title: preview.to_string(),
            preview: preview.to_string(),
            search_text: preview.to_lowercase(),
            path,
            tier_label: None,
            modified: None,
        }
    }

    /// `note_age_label` at `now` for a note changed `ago` earlier (negative:
    /// later), in a fixed UTC-5 zone so calendar days are deterministic.
    fn age_at(now: &str, ago: chrono::TimeDelta) -> Option<String> {
        let now = chrono::DateTime::parse_from_rfc3339(now).expect("now");
        let modified: std::time::SystemTime = (now - ago).into();
        note_age_label(Some(modified), &now)
    }

    #[test]
    fn note_age_label_boundaries() {
        use chrono::TimeDelta as D;
        let noon = "2026-11-20T12:00:00-05:00";
        let cases = [
            (noon, D::zero(), "now"),
            (noon, D::seconds(59), "now"),
            (noon, D::seconds(60), "1m"),
            (noon, D::seconds(59 * 60 + 59), "59m"),
            (noon, D::hours(1), "1h"),
            (noon, D::hours(24) - D::seconds(1), "23h"),
            (noon, D::hours(24), "Yesterday"),
            (noon, D::hours(36), "Yesterday"),
            (noon, D::hours(36) + D::seconds(1), "2d"),
            (noon, D::days(6), "6d"),
            (noon, D::days(7), "Nov 13"),
            (noon, D::days(200), "May 4"),
            (noon, D::days(365), "Nov 20, 2025"),
            (noon, D::seconds(-30), "now"),
            (noon, D::days(-3), "now"),
            // Calendar days, not 24-hour blocks: 25 hours before 00:30 is the
            // day before yesterday.
            ("2026-11-20T00:30:00-05:00", D::hours(25), "2d"),
            ("2026-11-20T23:30:00-05:00", D::hours(25), "Yesterday"),
            (
                "2026-11-20T00:30:00-05:00",
                D::days(7) - D::hours(1),
                "Nov 13",
            ),
        ];
        for (now, ago, expected) in cases {
            assert_eq!(
                age_at(now, ago).as_deref(),
                Some(expected),
                "{now} minus {ago}"
            );
        }
        let now = chrono::DateTime::parse_from_rfc3339(noon).expect("now");
        assert_eq!(note_age_label(None, &now), None);
    }

    fn replace_with_text_editor(app: &mut PlexiApp, pane_id: u64, path: std::path::PathBuf) {
        let view_pane = ViewPane {
            incarnation: Default::default(),
            pip_status: None,
            id: pane_id,
            runtime: ViewRuntime::Builtin(Box::new(
                crate::app::text_editor_view::TextEditorView::new(path),
            )),
            workspace_root: std::env::temp_dir(),
            permissions: PluginPermissions::builtin(),
            manifest_id: "text-editor".to_string(),
            name: "Text Editor".to_string(),
            pane_group: None,
            linked_pane_id: None,
            overlay_replaced: None,
            agent: None,
            slots: std::collections::HashMap::new(),
            semantic_state: Default::default(),
        };

        // A test fixture swapping the occupant: take it out (recording the
        // departure) before installing the editor under the same id.
        app.windows[0].take_pane(pane_id);
        app.windows[0]
            .panes
            .insert(pane_id, Pane::View(Box::new(view_pane)))
            .unwrap();
    }

    fn state_path(state: &serde_json::Value) -> String {
        state
            .get("path")
            .and_then(|v| v.as_str())
            .expect("text editor path")
            .to_string()
    }

    fn picker_frame_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            ..Default::default()
        }
    }

    fn draw_picker_frame(app: &mut PlexiApp, ctx: &egui::Context) {
        let _ = ctx.run_ui(picker_frame_input(), |ui| app.draw_notes_picker(ui.ctx()));
    }

    fn press_picker_key(app: &mut PlexiApp, ctx: &egui::Context, key: egui::Key) {
        let mut input = picker_frame_input();
        input.events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run_ui(input, |ui| {
            let mut input = crate::app::input_router::PlexiInput::take_from(ui.ctx());
            app.notes_picker_handle_key(&mut input);
            app.notes_picker_flush_copy(ui.ctx());
        });
    }

    fn picker_scroll_offset(ctx: &egui::Context) -> f32 {
        let id = egui::Id::new("notes_picker")
            .with("overlay")
            .with(egui::Id::from("child"))
            .with(egui::Id::new("modal_content"))
            .with(egui::Id::new("notes_picker_halves"))
            .with(egui::Id::new("notes_picker_list_half"))
            .with(egui::Id::new("notes_picker_list"));
        egui::scroll_area::State::load(ctx, id)
            .expect("notes picker scroll state")
            .offset
            .y
    }

    fn set_picker_scroll_offset(ctx: &egui::Context, offset: f32) {
        let id = egui::Id::new("notes_picker")
            .with("overlay")
            .with(egui::Id::from("child"))
            .with(egui::Id::new("modal_content"))
            .with(egui::Id::new("notes_picker_halves"))
            .with(egui::Id::new("notes_picker_list_half"))
            .with(egui::Id::new("notes_picker_list"));
        let mut state = egui::scroll_area::State::load(ctx, id).expect("notes picker scroll state");
        state.offset.y = offset;
        state.store(ctx, id);
    }

    #[test]
    fn notes_picker_scroll_follows_keyboard_selection_in_both_directions() {
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx.clone(), frame_tick);
        app.notes_picker_entries = (0..30)
            .map(|i| picker_entry(format!("/tmp/note-{i}.md").into(), &format!("note {i}")))
            .collect();
        app.push_focus_layer(FocusKind::NotesPicker);

        draw_picker_frame(&mut app, &ctx);
        for _ in 0..18 {
            press_picker_key(&mut app, &ctx, egui::Key::ArrowDown);
        }
        draw_picker_frame(&mut app, &ctx);
        let offset_after_down = picker_scroll_offset(&ctx);
        assert_eq!(app.notes_picker_selected, 18);
        assert!(
            offset_after_down > 0.0,
            "selection past the visible window must scroll down"
        );

        for _ in 0..15 {
            press_picker_key(&mut app, &ctx, egui::Key::ArrowUp);
        }
        draw_picker_frame(&mut app, &ctx);
        let offset_after_up = picker_scroll_offset(&ctx);
        assert_eq!(app.notes_picker_selected, 3);
        assert!(
            offset_after_up < offset_after_down,
            "selection above the visible window must scroll back up"
        );
    }

    #[test]
    fn notes_picker_query_reset_keeps_first_result_visible_after_wheel_scroll() {
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx.clone(), frame_tick);
        app.notes_picker_entries = (0..30)
            .map(|i| picker_entry(format!("/tmp/note-{i}.md").into(), &format!("note {i}")))
            .collect();
        app.push_focus_layer(FocusKind::NotesPicker);

        draw_picker_frame(&mut app, &ctx);
        set_picker_scroll_offset(&ctx, 480.0);
        // Query handling happens after the list has been drawn for the frame.
        // The reset must survive into the next draw, otherwise the selected
        // first result retains a wheel offset from the prior result set.
        assert!(app.notes_picker_apply_query("note".into()));
        draw_picker_frame(&mut app, &ctx);

        assert!(
            picker_scroll_offset(&ctx) < 480.0,
            "a new query must restore its selected first result instead of preserving an old wheel offset"
        );
    }

    #[test]
    fn notes_picker_focuses_existing_text_editor_instead_of_reopening_same_path() {
        let ctx = egui::Context::default();
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);

        let note_path = std::env::temp_dir().join(format!(
            "plexi-notes-picker-duplicate-{}.md",
            std::process::id()
        ));
        let other_path = std::env::temp_dir().join(format!(
            "plexi-notes-picker-other-{}.md",
            std::process::id()
        ));

        let (existing_tile, existing_pane) = app.add_test_pane();
        let (focused_tile, focused_pane) = app.add_test_pane();
        replace_with_text_editor(&mut app, existing_pane, note_path.clone());
        replace_with_text_editor(&mut app, focused_pane, other_path.clone());

        app.windows[0].focused_pane = Some(focused_tile);
        app.notes_picker_entries = vec![picker_entry(note_path.clone(), "note")];
        app.notes_picker_selected = 0;
        app.push_focus_layer(FocusKind::NotesPicker);

        app.notes_picker_open_selected();

        assert_eq!(app.windows[0].focused_pane, Some(existing_tile));
        assert_eq!(
            app.find_open_text_editor_tile(0, &note_path),
            Some((existing_tile, existing_pane))
        );

        let focused_state = app.windows[0]
            .panes
            .get(&focused_pane)
            .and_then(|pane| pane.as_view())
            .and_then(|pane| pane.runtime.serialize_state())
            .expect("focused text editor state");
        assert_eq!(
            state_path(&focused_state),
            other_path.to_string_lossy().to_string()
        );
        assert!(!app.focus_stack.contains(&FocusKind::NotesPicker));
    }

    #[test]
    fn notes_picker_focuses_existing_text_editor_for_alias_path() {
        let ctx = egui::Context::default();
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);
        let dir =
            std::env::temp_dir().join(format!("plexi-notes-picker-alias-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let note_path = dir.join("note.md");
        let alias_path = dir.join(".").join("note.md");

        let (existing_tile, existing_pane) = app.add_test_pane();
        let (focused_tile, focused_pane) = app.add_test_pane();
        replace_with_text_editor(&mut app, existing_pane, note_path.clone());
        replace_with_text_editor(&mut app, focused_pane, dir.join("other.md"));

        app.windows[0].focused_pane = Some(focused_tile);
        app.notes_picker_entries = vec![picker_entry(alias_path, "note")];
        app.notes_picker_selected = 0;
        app.push_focus_layer(FocusKind::NotesPicker);

        app.notes_picker_open_selected();

        assert_eq!(app.windows[0].focused_pane, Some(existing_tile));
        assert_eq!(
            app.find_open_text_editor_tile(0, &note_path),
            Some((existing_tile, existing_pane))
        );
        assert!(!app.focus_stack.contains(&FocusKind::NotesPicker));

        let focused_state = app.windows[0]
            .panes
            .get(&focused_pane)
            .and_then(|pane| pane.as_view())
            .and_then(|pane| pane.runtime.serialize_state())
            .expect("focused text editor state");
        assert!(state_path(&focused_state).ends_with("other.md"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Rollup end to end through `open_notes_picker`, on real tier directories:
    /// a note in a nested tier shows in the nested project's picker *and* in the
    /// enclosing one, an enclosing project's note never leaks down, a
    /// textual-prefix sibling is never aggregated, and the global tier is visible
    /// from everywhere.
    ///
    /// Rollup is now a filesystem property, so this seeds `<root>/.plexi/notes/`
    /// dirs rather than registering descendant contexts — a nested tier rolls up
    /// whether or not a live context is anchored at it.
    #[test]
    fn notes_picker_rolls_up_nested_tiers_and_the_global_tier() {
        let ctx = egui::Context::default();
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);

        let base = std::env::temp_dir().join(format!(
            "plexi-notes-tier-picker-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let profile = base.join("profile");
        let shared = base.join("shared");
        std::fs::create_dir_all(&profile).expect("profile");
        std::fs::create_dir_all(&shared).expect("shared");
        let _profile_guard = crate::config::set_test_profile_dir(profile);
        let _shared_guard = crate::config::set_test_shared_dir(shared.clone());

        let parent_root = base.join("proj");
        let child_root = parent_root.join("sub");
        // Textual-prefix sibling that must never be aggregated.
        let sibling_root = base.join("projx");

        let seed = |dir: std::path::PathBuf, title: &str| {
            std::fs::create_dir_all(&dir).expect("tier dir");
            std::fs::write(dir.join(format!("{title}.md")), format!("body of {title}"))
                .expect("seed note");
        };
        seed(crate::notes::context_notes_dir(&parent_root), "parent-note");
        seed(crate::notes::context_notes_dir(&child_root), "child-note");
        seed(
            crate::notes::context_notes_dir(&sibling_root),
            "sibling-note",
        );
        seed(crate::notes::global_notes_dir(), "global-note");

        let mk_ctx = |id: u64, name: &str, root: &std::path::Path| crate::host::context::Context {
            name: name.to_string().into(),
            root: root.to_path_buf(),
            description: None,
            context_id: id,
            parent_id: None,
            depth: 0,
            parked: false,
        };
        // Slot 0 is the constructor's own context; append the two under test.
        app.router.push(mk_ctx(10, "proj", &parent_root));
        app.router.push(mk_ctx(11, "sub", &child_root));
        let parent_idx = app.router.position(|c| c.context_id == 10).expect("parent");
        let child_idx = app.router.position(|c| c.context_id == 11).expect("child");

        let titles = |app: &PlexiApp| -> Vec<String> {
            app.notes_picker_entries
                .iter()
                .map(|e| e.title.clone())
                .collect()
        };

        app.router.set_active(parent_idx);
        app.open_notes_picker();
        app.finish_notes_index_refresh_for_test();
        let from_parent = titles(&app);
        assert!(
            from_parent.contains(&"body of parent-note".to_string()),
            "the enclosing project sees its own tier: {from_parent:?}"
        );
        assert!(
            from_parent.contains(&"body of child-note".to_string()),
            "a nested tier rolls up: {from_parent:?}"
        );
        assert!(
            !from_parent.contains(&"body of sibling-note".to_string()),
            "projx is a textual prefix, not nested under proj: {from_parent:?}"
        );
        assert!(
            from_parent.contains(&"body of global-note".to_string()),
            "the global tier is visible from every context: {from_parent:?}"
        );
        assert_eq!(
            app.notes_picker_entries
                .iter()
                .find(|e| e.title == "body of child-note")
                .and_then(|e| e.tier_label.clone()),
            Some("sub".to_string()),
            "nested rows carry their relative path for the master view"
        );

        app.router.set_active(child_idx);
        app.open_notes_picker();
        app.finish_notes_index_refresh_for_test();
        let from_child = titles(&app);
        assert!(from_child.contains(&"body of child-note".to_string()));
        assert!(
            !from_child.contains(&"body of parent-note".to_string()),
            "no walk upward into the enclosing tier: {from_child:?}"
        );
        assert!(
            from_child.contains(&"body of global-note".to_string()),
            "the global tier is still visible: {from_child:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cmd+O with a warm index returns before any directory walk. The refresh
    /// still runs, on another thread; this thread's walk counter stays put.
    #[test]
    fn notes_picker_open_with_warm_cache_does_not_walk() {
        let ctx = egui::Context::default();
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);

        let base = std::env::temp_dir().join(format!(
            "plexi-notes-open-cache-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let profile = base.join("profile");
        let shared = base.join("shared");
        std::fs::create_dir_all(&profile).expect("profile");
        std::fs::create_dir_all(&shared).expect("shared");
        let _profile_guard = crate::config::set_test_profile_dir(profile);
        let _shared_guard = crate::config::set_test_shared_dir(shared.clone());

        let root = base.join("proj");
        std::fs::create_dir_all(&root).expect("root");
        let tier = crate::notes::context_notes_dir(&root);
        std::fs::create_dir_all(&tier).expect("tier");
        std::fs::write(
            tier.join("cached.md"),
            "---\ntitle: \"Cached\"\n---\nbody\n",
        )
        .expect("seed");
        std::fs::create_dir_all(shared.join("notes")).expect("global tier");

        let active_idx = app.router.active_idx();
        app.router.get_mut(active_idx).root = root.clone();
        let query = crate::notes::NotesDiscovery {
            active_root: Some(root.clone()),
            known_roots: vec![root.clone()],
            global_notes: crate::notes::global_notes_dir(),
            home: Some(base.clone()),
            cached_tiers: Vec::new(),
        };
        let snapshot = crate::notes::build_notes_index(&query);
        let generation = app.notes_index.generation();
        assert!(app.notes_index.store(&root, snapshot, generation));
        app.notes_index_loaded = true;

        crate::notes::reset_notes_walk_dirs_for_test();
        let started = std::time::Instant::now();
        app.open_notes_picker();
        let open_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            crate::notes::notes_walk_dirs(),
            0,
            "Cmd+O must publish the cache without walking"
        );
        assert!(
            app.notes_picker_entries
                .iter()
                .any(|entry| entry.title == "Cached"),
            "the warm cache is what the picker shows"
        );
        eprintln!("picker_open_ms={open_ms:.3} walk_dirs=0");

        app.finish_notes_index_refresh_for_test();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn notes_picker_open_selected_lands_caret_at_document_end() {
        let ctx = egui::Context::default();
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);

        let profile = std::env::temp_dir().join(format!(
            "plexi-notes-picker-caret-end-{}",
            std::process::id()
        ));
        let _guard = crate::config::set_test_profile_dir(profile.clone());
        let _shared = crate::config::set_test_shared_dir(profile.join("shared"));
        // Must be a real tier: `is_note` gates caret-at-end, and only a note in a
        // tier is a note.
        let notes_dir = crate::notes::global_notes_dir();
        std::fs::create_dir_all(&notes_dir).expect("create notes dir");
        let note_path = notes_dir.join("note.md");
        let note_body = "first line\nsecond line\nthird line";
        std::fs::write(&note_path, note_body).expect("seed note");
        let other_path = notes_dir.join("other.md");
        std::fs::write(&other_path, "unrelated").expect("seed other note");

        let (_existing_tile, _existing_pane) = app.add_test_pane();
        let (focused_tile, focused_pane) = app.add_test_pane();
        replace_with_text_editor(&mut app, focused_pane, other_path);

        app.windows[0].focused_pane = Some(focused_tile);
        app.notes_picker_entries = vec![picker_entry(note_path.clone(), "note")];
        app.notes_picker_selected = 0;
        app.push_focus_layer(FocusKind::NotesPicker);

        app.notes_picker_open_selected();

        let semantic = app.windows[0]
            .panes
            .get(&focused_pane)
            .and_then(|pane| pane.as_view())
            .and_then(|pane| pane.runtime.semantic_details())
            .expect("focused text editor semantic state");
        assert_eq!(
            semantic["caret"].as_u64(),
            Some(note_body.len() as u64),
            "caret should land at doc end, not offset 0"
        );
        // No viewport has rendered yet. The scroll target must stay in source
        // coordinates until wrapping is known; the host-level wrapped-note
        // regression checks visibility after the first rendered frames.
        let runtime = &mut app.windows[0]
            .panes
            .get_mut(&focused_pane)
            .expect("focused pane")
            .as_view_mut()
            .expect("editor plugin")
            .runtime;
        let ViewRuntime::Builtin(editor) = runtime else {
            panic!("expected builtin editor")
        };
        let editor = editor
            .as_any_mut()
            .downcast_mut::<crate::app::text_editor_view::TextEditorView>()
            .expect("text editor");
        assert_eq!(
            editor.test_view().pending_reveal,
            Some(crate::editor::view::Reveal::caret(
                crate::editor::cursor::Cursor::new(2, "third line".len())
            ))
        );

        let _ = std::fs::remove_dir_all(&profile);
    }

    /// Dispatch one picker chord through the picker's key handler.
    fn press_picker_chord(
        app: &mut PlexiApp,
        ctx: &egui::Context,
        modifiers: egui::Modifiers,
        key: egui::Key,
    ) {
        let mut input = picker_frame_input();
        input.events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        });
        let _ = ctx.run_ui(input, |ui| {
            let mut input = crate::app::input_router::PlexiInput::take_from(ui.ctx());
            app.notes_picker_handle_key(&mut input);
            app.notes_picker_flush_copy(ui.ctx());
        });
    }

    /// Wait for the picker's background copy/cut work, applying each result in
    /// an egui pass the way `App::logic` does, and return the text egui was
    /// actually handed for the clipboard rather than only intermediate state.
    fn finish_clip(app: &mut PlexiApp, ctx: &egui::Context) -> Vec<String> {
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
        let mut copied = Vec::new();
        loop {
            let output = ctx.run_ui(picker_frame_input(), |ui| {
                app.drain_notes_clip_jobs(ui.ctx());
            });
            copied.extend(output.platform_output.commands.iter().filter_map(
                |command| match command {
                    egui::OutputCommand::CopyText(text) => Some(text.clone()),
                    _ => None,
                },
            ));
            if app.notes_clip_jobs.is_empty() {
                return copied;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "notes picker background work did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn picker_with_notes(
        tag: &str,
        bodies: &[&str],
    ) -> (PlexiApp, egui::Context, Vec<std::path::PathBuf>) {
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx.clone(), frame_tick);
        let paths: Vec<std::path::PathBuf> = bodies
            .iter()
            .enumerate()
            .map(|(i, body)| {
                let path = std::env::temp_dir().join(format!(
                    "plexi-notes-picker-{tag}-{}-{i}.md",
                    std::process::id()
                ));
                std::fs::write(&path, body).expect("seed note");
                path
            })
            .collect();
        app.notes_picker_entries = paths
            .iter()
            .zip(bodies)
            .map(|(p, b)| picker_entry(p.clone(), b))
            .collect();
        app.notes_picker_selected = 0;
        app.push_focus_layer(FocusKind::NotesPicker);
        (app, ctx, paths)
    }

    /// The preview once its background read has landed: ask, drain the way
    /// `App::logic` does until no read is in flight, and ask again.
    fn settled_preview(app: &mut PlexiApp) -> Option<std::sync::Arc<str>> {
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
        loop {
            let text = app.notes_picker_preview_text();
            if app.notes_picker_preview_job.is_none() {
                return text;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "notes picker preview read did not land"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
            app.drain_notes_preview_read();
        }
    }

    #[test]
    fn notes_picker_preview_does_not_cache_a_result_after_selection_moves() {
        let mut h = crate::testing::HostHarness::new();
        let dir = tempfile::tempdir().unwrap();
        for name in ["first", "second"] {
            let path = dir.path().join(name);
            std::fs::write(&path, name).unwrap();
            h.app.notes_picker_entries.push(picker_entry(path, name));
        }
        assert!(h.app.notes_picker_preview_text().is_none());
        h.app.notes_picker_selected = 1;
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
        while h.app.notes_picker_preview_job.is_some() {
            assert!(std::time::Instant::now() < deadline);
            h.hidden_frame();
        }
        std::fs::write(&h.app.notes_picker_entries[0].path, "updated").unwrap();
        h.app.notes_picker_selected = 0;
        assert!(h.app.notes_picker_preview_text().is_none());
        assert_eq!(settled_preview(&mut h.app).as_deref(), Some("updated"));
    }

    #[test]
    fn notes_picker_preview_caps_text_without_truncating_copy() {
        let mut h = crate::testing::HostHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.md");
        let prefix = "x".repeat(crate::file_browser::helpers::TEXT_PREVIEW_MAX_BYTES as usize - 1);
        let body = format!("{prefix}🌱end");
        std::fs::write(&path, &body).unwrap();
        h.app
            .notes_picker_entries
            .push(picker_entry(path.clone(), "large"));
        let preview = settled_preview(&mut h.app).unwrap();
        assert!(preview.starts_with("Preview truncated\n"));
        assert!(preview.ends_with(&prefix));
        assert_eq!(read_note_body(&path).unwrap(), body);
    }

    #[test]
    fn notes_picker_preview_rejects_late_result_for_previous_selection() {
        let mut h = crate::testing::HostHarness::new();
        let dir = tempfile::tempdir().unwrap();
        for body in ["first", "second"] {
            let path = dir.path().join(format!("{body}.md"));
            std::fs::write(&path, body).unwrap();
            h.app.notes_picker_entries.push(picker_entry(path, body));
        }
        assert!(h.app.notes_picker_preview_text().is_none());
        assert!(h.app.notes_picker_preview_job.is_some());
        h.app.notes_picker_selected = 1;
        // Drain the old request before the new selection asks for its first preview.
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
        while h.app.notes_picker_preview_job.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "first preview stalled"
            );
            h.hidden_frame();
        }
        assert!(h.app.notes_picker_preview_text().is_none());
        assert_eq!(settled_preview(&mut h.app).as_deref(), Some("second"));
    }

    #[test]
    fn notes_picker_preview_detects_same_length_edit() {
        let mut h = crate::testing::HostHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "before").unwrap();
        // Backdate the first version so even a coarse clock sees the rewrite.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        h.app
            .notes_picker_entries
            .push(picker_entry(path.clone(), "before"));
        h.app.push_focus_layer(FocusKind::NotesPicker);
        assert_eq!(settled_preview(&mut h.app).as_deref(), Some("before"));
        h.app.close_notes_picker();
        std::fs::write(&path, "edited").unwrap();
        h.app.push_focus_layer(FocusKind::NotesPicker);
        assert_eq!(settled_preview(&mut h.app).as_deref(), Some("edited"));
    }

    #[test]
    fn notes_picker_preview_shows_selected_content_and_follows_selection() {
        let (mut app, ctx, paths) = picker_with_notes("preview", &["alpha body", "beta body"]);
        assert_eq!(settled_preview(&mut app).as_deref(), Some("alpha body"));
        draw_picker_frame(&mut app, &ctx);
        press_picker_key(&mut app, &ctx, egui::Key::ArrowDown);
        assert_eq!(settled_preview(&mut app).as_deref(), Some("beta body"));
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Stint 1270: the preview cache is validated against the file, so an
    /// edit made between two opens shows on the next open without moving the
    /// selection away and back.
    #[test]
    fn notes_picker_preview_follows_an_edit_made_between_opens() {
        let (mut app, _ctx, paths) = picker_with_notes("preview-edit", &["top note", "other"]);
        assert_eq!(settled_preview(&mut app).as_deref(), Some("top note"));
        app.close_notes_picker();
        std::fs::write(&paths[0], "top note, edited in its editor pane").expect("edit note");
        app.push_focus_layer(FocusKind::NotesPicker);
        assert_eq!(
            app.notes_picker_preview_text().as_deref(),
            Some("top note"),
            "opening shows the cached text at once; the file check runs off the UI thread"
        );
        assert_eq!(
            settled_preview(&mut app).as_deref(),
            Some("top note, edited in its editor pane"),
            "a reopened picker must swap in the edited body"
        );
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn notes_picker_preview_keeps_the_cached_text_when_the_note_is_unchanged() {
        let (mut app, _ctx, paths) = picker_with_notes("preview-same", &["unchanged body"]);
        let first = settled_preview(&mut app).expect("preview");
        app.close_notes_picker();
        app.push_focus_layer(FocusKind::NotesPicker);
        let again = settled_preview(&mut app).expect("preview");
        assert!(
            std::sync::Arc::ptr_eq(&first, &again),
            "an unchanged note must reuse the cached text, not re-read it"
        );
        let _ = std::fs::remove_file(&paths[0]);
    }

    /// Baseline regression: a real saved capture's clipboard payload is exactly
    /// its parsed body. The assertion reads the egui clipboard command, and
    /// reverting the body projection in `read_note_body` makes it fail because
    /// the envelope returns to the payload.
    #[test]
    fn notes_picker_preview_and_copy_share_the_note_body_without_metadata() {
        // Written the way `write_note` writes a capture: a blank line after
        // the envelope, which is not part of the body (stint 1420).
        let body = "# Heading\n\nbody line 1\nbody line 2\n";
        let full = format!(
            "---\ntitle: \"\"\ncaptured_at: \"2026-10-26T22:00:00Z\"\nsource: \"scratchpad\"\ncwd: \"/tmp\"\n---\n\n{body}"
        );
        let (mut app, ctx, paths) = picker_with_notes("frontmatter", &[full.as_str()]);
        let before = std::fs::read(&paths[0]).expect("read note before copy");
        assert_eq!(settled_preview(&mut app).as_deref(), Some(body));

        press_picker_chord(&mut app, &ctx, egui::Modifiers::COMMAND, egui::Key::C);
        assert_eq!(
            finish_clip(&mut app, &ctx),
            vec![body.to_string()],
            "clipboard must carry the body, not storage metadata"
        );
        assert_eq!(app.notes_picker_last_copied.as_deref(), Some(body));
        assert_eq!(
            std::fs::read(&paths[0]).expect("read note after copy"),
            before,
            "copy must not modify the backing file"
        );
        assert!(
            !app.focus_stack.contains(&FocusKind::NotesPicker),
            "successful copy must close the picker"
        );
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    /// A delimiter block the user typed is not storage metadata; the clipboard
    /// payload keeps it, along with fenced code and line breaks.
    #[test]
    fn notes_picker_copy_preserves_user_delimiter_blocks_and_markdown() {
        let content = "---\ntags: [a, b]\n---\n\ntop line\n\n```sh\necho hi\n```\n";
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx.clone(), frame_tick);
        let path = std::env::temp_dir().join(format!(
            "plexi-notes-picker-user-delimiter-{}.md",
            std::process::id()
        ));
        std::fs::write(&path, content).expect("seed note");
        app.notes_picker_entries = vec![picker_entry(path.clone(), content)];
        app.notes_picker_selected = 0;
        app.push_focus_layer(FocusKind::NotesPicker);

        press_picker_chord(&mut app, &ctx, egui::Modifiers::COMMAND, egui::Key::C);
        assert_eq!(finish_clip(&mut app, &ctx), vec![content.to_string()]);
        assert_eq!(app.notes_picker_last_copied.as_deref(), Some(content));
        let _ = std::fs::remove_file(&path);
    }

    /// Copy closes the picker by popping its layer, so whatever owned focus
    /// before the picker opened owns it again.
    #[test]
    fn notes_picker_copy_restores_the_layer_under_it() {
        let (mut app, ctx, paths) = picker_with_notes("copy-focus", &["copy me"]);
        // Stands in for the surface that owned focus before the picker opened.
        let picker_open = app.focus_stack.dismiss(FocusKind::NotesPicker).is_some();
        app.focus_stack.open(FocusKind::CommandPalette, None);
        if picker_open {
            app.focus_stack.open(FocusKind::NotesPicker, None);
        }
        press_picker_chord(&mut app, &ctx, egui::Modifiers::COMMAND, egui::Key::C);
        assert_eq!(
            app.focus_stack.top().as_ref(),
            Some(&FocusKind::CommandPalette),
            "the layer under the picker must be restored"
        );
        let _ = std::fs::remove_file(&paths[0]);
    }

    #[test]
    fn notes_picker_cmd_c_copies_content_and_closes_picker() {
        let (mut app, ctx, paths) = picker_with_notes("copy", &["copy me"]);
        press_picker_chord(&mut app, &ctx, egui::Modifiers::COMMAND, egui::Key::C);
        assert!(
            !app.focus_stack.contains(&FocusKind::NotesPicker),
            "Cmd+C must close the notes picker in the frame it is pressed"
        );
        assert_eq!(finish_clip(&mut app, &ctx), vec!["copy me".to_string()]);
        assert_eq!(app.notes_picker_last_copied.as_deref(), Some("copy me"));
        assert!(paths[0].exists());
        let _ = std::fs::remove_file(&paths[0]);
    }

    #[test]
    fn notes_picker_cmd_c_read_failure_closes_and_reports_with_a_notice() {
        let (mut app, ctx, paths) = picker_with_notes("copy-fail", &["missing note"]);
        let _ = std::fs::remove_file(&paths[0]);
        press_picker_chord(&mut app, &ctx, egui::Modifiers::COMMAND, egui::Key::C);
        assert!(
            !app.focus_stack.contains(&FocusKind::NotesPicker),
            "copy is optimistic: the picker closes before the read"
        );
        assert!(finish_clip(&mut app, &ctx).is_empty());
        assert!(app.notes_picker_last_copied.is_none());
        let (notice, _) = app.notes_picker_notice.as_ref().expect("failure notice");
        assert!(notice.contains("Can't copy"), "{notice}");
    }

    #[test]
    fn notes_picker_delete_closes_open_editor_pane_and_does_not_recreate_file() {
        let (mut app, ctx, paths) = picker_with_notes("delete-open", &["open note"]);
        let (_tile, pane_id) = app.add_test_pane();
        replace_with_text_editor(&mut app, pane_id, paths[0].clone());
        let (focused_tile, _other) = app.add_test_pane();
        app.windows[0].focused_pane = Some(focused_tile);

        press_picker_chord(
            &mut app,
            &ctx,
            egui::Modifiers::COMMAND,
            egui::Key::Backspace,
        );

        assert!(
            !app.windows[0].panes.contains_key(&pane_id),
            "editor pane must close"
        );
        assert!(!paths[0].exists());
        assert!(app.notes_picker_entries.is_empty());
        assert!(app.focus_stack.contains(&FocusKind::NotesPicker));
        draw_picker_frame(&mut app, &ctx);
        assert!(
            !paths[0].exists(),
            "closed editor must not recreate the note"
        );
    }

    #[test]
    fn notes_picker_deletes_closed_note_and_bounds_selection() {
        let ctx = egui::Context::default();
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);
        let note_path = std::env::temp_dir().join(format!(
            "plexi-notes-picker-delete-closed-{}.md",
            std::process::id()
        ));
        std::fs::write(&note_path, "delete").expect("seed note");

        app.notes_picker_entries = vec![picker_entry(note_path.clone(), "delete")];
        app.notes_picker_selected = 0;

        app.notes_picker_delete_entry(0);

        assert!(app.notes_picker_entries.is_empty());
        assert_eq!(app.notes_picker_selected, 0);
        assert!(!note_path.exists());
    }

    #[test]
    fn notes_picker_empty_query_orders_across_tiers_by_recency() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let global = dir.path().join("global");
        let primary = crate::notes::context_notes_dir(&root);
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        for (path, seconds) in [(primary.join("old.md"), 10), (global.join("new.md"), 20)] {
            std::fs::write(
                &path,
                path.file_stem().unwrap().to_string_lossy().as_bytes(),
            )
            .unwrap();
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
                .unwrap();
        }
        let snapshot = crate::notes::build_notes_index(&crate::notes::NotesDiscovery {
            active_root: Some(root),
            known_roots: vec![],
            global_notes: global,
            home: None,
            cached_tiers: vec![],
        });
        let ctx = egui::Context::default();
        let (mut app, _) =
            PlexiApp::new_for_test(ctx, crate::platform::logging::FrameTick::default());
        app.notes_picker_entries = snapshot.entries;
        let titles: Vec<_> = app
            .notes_picker_filtered()
            .iter()
            .map(|&i| app.notes_picker_entries[i].title.as_str())
            .collect();
        assert_eq!(titles, ["new", "old"]);
    }

    #[test]
    fn notes_picker_filter_ranks_title_matches_first() {
        let ctx = egui::Context::default();
        let frame_tick = crate::platform::logging::FrameTick::default();
        let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);

        let mk = |title: &str, body: &str| NotePickerEntry {
            path: std::path::PathBuf::from(format!("/tmp/{title}.md")),
            title: title.to_string(),
            preview: body.to_string(),
            search_text: format!("{title} {body}").to_lowercase(),
            tier_label: None,
            modified: None,
        };
        app.notes_picker_entries = vec![
            mk("groceries", "milk and eggs"),
            mk("project ideas", "groceries plugin concept"),
            mk("unrelated", "nothing here"),
        ];

        app.notes_picker_query = "groceries".to_string();
        let filtered = app.notes_picker_filtered();
        assert_eq!(filtered, vec![0, 1]);

        app.notes_picker_query.clear();
        assert_eq!(app.notes_picker_filtered(), vec![0, 1, 2]);
    }

    /// A harness with one focused pane and the picker open on a single note.
    fn harness_with_note(
        dir: &std::path::Path,
    ) -> (crate::testing::HostHarness, std::path::PathBuf) {
        let mut h = crate::testing::HostHarness::new();
        let pane = h.add_test_pane();
        h.focus_pane(pane);
        let path = dir.join("note.md");
        std::fs::write(&path, b"original\nbytes\n").unwrap();
        h.app.notes_picker_entries = vec![picker_entry(path.clone(), "note")];
        h.app.push_focus_layer(FocusKind::NotesPicker);
        h.run_frames(2);
        (h, path)
    }

    /// Runs one frame and reports whether the undo toast painted in it.
    fn undo_toast_painted(h: &mut crate::testing::HostHarness) -> bool {
        let id = egui::Id::new("notes_delete_undo_rect");
        let ctx = h.app.ctx.clone();
        ctx.data_mut(|data| data.remove::<egui::Rect>(id));
        h.run_frames(1);
        ctx.data(|data| data.get_temp::<egui::Rect>(id)).is_some()
    }

    fn age_undo(h: &mut crate::testing::HostHarness, by: std::time::Duration) {
        let deleted = h.app.notes_picker_undo.as_mut().expect("pending undo");
        deleted.at = deleted
            .at
            .checked_sub(by)
            .expect("clock has room to backdate");
    }

    #[test]
    fn notes_delete_undo_expires_after_its_dwell_even_after_the_picker_closes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, path) = harness_with_note(dir.path());
        h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
        assert!(!path.exists(), "delete moves the note to Trash at once");
        h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!h.app.focus_stack.contains(&FocusKind::NotesPicker));
        assert!(
            undo_toast_painted(&mut h),
            "the undo toast stays up inside its dwell after the picker closes"
        );

        age_undo(
            &mut h,
            style::TOAST_DWELL_UNDO + std::time::Duration::from_millis(50),
        );
        assert!(
            !undo_toast_painted(&mut h),
            "the undo toast must be gone once its dwell passes"
        );
        assert!(
            h.app.notes_picker_undo.is_none(),
            "expiry must clear the undo record so Cmd+Z and the toast agree"
        );

        h.app.push_focus_layer(FocusKind::NotesPicker);
        h.run_frames(1);
        h.press_key(egui::Key::Z, egui::Modifiers::COMMAND);
        assert!(
            !path.exists(),
            "Cmd+Z in a reopened picker must not undo an expired delete"
        );
    }

    #[test]
    fn notes_delete_undo_inside_its_dwell_restores_bytes_and_the_notice_expires() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, path) = harness_with_note(dir.path());
        h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
        assert!(!path.exists());
        age_undo(
            &mut h,
            style::TOAST_DWELL_UNDO.saturating_sub(std::time::Duration::from_secs(1)),
        );
        assert!(undo_toast_painted(&mut h), "still inside the dwell");
        h.press_key(egui::Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(std::fs::read(&path).unwrap(), b"original\nbytes\n");

        let (_, at) = h.app.notes_picker_notice.as_mut().expect("restored notice");
        *at = at
            .checked_sub(style::TOAST_DWELL_NOTICE + std::time::Duration::from_millis(50))
            .expect("clock has room to backdate");
        h.run_frames(1);
        assert!(
            h.app.notes_picker_notice.is_none(),
            "the restored notice clears after its dwell"
        );
    }

    /// A notice raised during the undo dwell stacks above the undo toast;
    /// it never hides the only way back for a deleted note.
    #[test]
    fn notes_undo_toast_stays_painted_while_a_notice_shows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, path) = harness_with_note(dir.path());
        h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
        assert!(!path.exists());
        h.app.notes_picker_notice = Some((
            "Couldn't copy another note".to_string(),
            std::time::Instant::now(),
        ));
        assert!(
            undo_toast_painted(&mut h),
            "the undo toast is drawn while a notice is up"
        );
    }

    fn set_editor_pane_unsaved(app: &mut PlexiApp, pane_id: u64, text: &str) {
        let runtime = &mut app.windows[0]
            .panes
            .get_mut(&pane_id)
            .expect("editor pane")
            .as_view_mut()
            .expect("view pane")
            .runtime;
        let ViewRuntime::Builtin(editor) = runtime else {
            panic!("expected builtin editor");
        };
        editor
            .as_any_mut()
            .downcast_mut::<crate::app::text_editor_view::TextEditorView>()
            .expect("text editor")
            .test_set_unsaved(text);
    }

    #[cfg(unix)]
    #[test]
    fn notes_picker_recovery_refuses_symlinked_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("recovery");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let note = dir.path().join("note.md");
        std::fs::write(&note, b"original").unwrap();
        assert!(move_to_recovery(&note, &link).is_err());
        assert_eq!(std::fs::read(&note).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(target).unwrap().count(), 0);
    }

    #[test]
    fn notes_picker_refuses_if_any_matching_editor_is_dirty() {
        let (mut app, ctx, paths) = picker_with_notes("dirty-duplicate", &["shared note"]);
        let (_, first) = app.add_test_pane();
        let (_, second) = app.add_test_pane();
        replace_with_text_editor(&mut app, first, paths[0].clone());
        replace_with_text_editor(&mut app, second, paths[0].clone());
        let initially_found = app
            .find_open_text_editor_pane_any_window(&paths[0])
            .unwrap();
        let dirty = if initially_found == first {
            second
        } else {
            first
        };
        set_editor_pane_unsaved(&mut app, dirty, "unsaved draft");
        press_picker_chord(
            &mut app,
            &ctx,
            egui::Modifiers::COMMAND,
            egui::Key::Backspace,
        );
        assert!(paths[0].exists());
        assert!(app
            .notes_picker_status
            .as_deref()
            .unwrap()
            .contains("unsaved edits"));
        let _ = std::fs::remove_file(&paths[0]);
    }

    #[test]
    fn notes_picker_refuses_delete_and_cut_when_open_editor_pane_is_dirty() {
        let (mut app, ctx, paths) = picker_with_notes("dirty-pane", &["dirty note", "other note"]);
        let (_tile, pane_id) = app.add_test_pane();
        replace_with_text_editor(&mut app, pane_id, paths[0].clone());
        set_editor_pane_unsaved(&mut app, pane_id, "unsaved draft");

        press_picker_chord(
            &mut app,
            &ctx,
            egui::Modifiers::COMMAND,
            egui::Key::Backspace,
        );
        assert!(paths[0].exists(), "dirty note file must remain on disk");
        assert!(
            app.windows[0].panes.contains_key(&pane_id),
            "dirty editor pane must remain open"
        );
        let delete_err = app
            .notes_picker_status
            .as_deref()
            .expect("status error set on refused delete");
        assert!(delete_err.contains("delete"));
        assert!(delete_err.contains("unsaved edits"));

        press_picker_chord(&mut app, &ctx, egui::Modifiers::COMMAND, egui::Key::X);
        assert!(paths[0].exists(), "dirty note file must remain on disk");
        assert!(app.windows[0].panes.contains_key(&pane_id));
        assert!(
            app.notes_picker_last_copied.is_none(),
            "refused cut must not copy to clipboard"
        );
        let cut_err = app
            .notes_picker_status
            .as_deref()
            .expect("status error set on refused cut");
        assert!(cut_err.contains("cut"));
        assert!(cut_err.contains("unsaved edits"));

        // Moving selection clears the status error.
        press_picker_key(&mut app, &ctx, egui::Key::ArrowDown);
        assert!(app.notes_picker_status.is_none());
        press_picker_key(&mut app, &ctx, egui::Key::ArrowUp);

        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }
}
