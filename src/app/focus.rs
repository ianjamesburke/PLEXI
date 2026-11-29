//! Focus, navigation, and configuration methods for PlexiApp.

use super::PendingNotification;
use super::PlexiApp;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const FOCUS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusLogOutcome {
    Unchanged,
    Started,
    Transition,
    Heartbeat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusSegmentReason {
    PaneSwitch,
    Shutdown,
}

impl FocusSegmentReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::PaneSwitch => "pane_switch",
            Self::Shutdown => "shutdown",
        }
    }
}

/// Stable identity for a single overlay on `PlexiApp.focus_stack`.
///
/// This is a **fieldless discriminant used purely for identity** — membership
/// tests (`focus_stack` contains/last), promotion ordering, and log labels.
/// It is NOT a state-bearing dispatch enum (the enum it replaced was matched
/// on 15 arms to route keyboard + render): keyboard handling and rendering now
/// dispatch through the [`FocusOwner`]
/// trait. `FocusKind::owner()` maps a kind to its `&'static dyn FocusOwner`,
/// and the two dispatch sites in `update()` call `handle_key`/`draw` on that
/// token instead of matching 15 arms. Every overlay's working state stays on
/// `PlexiApp`, where the per-frame reconcile-from-flags helpers
/// (`reconcile_focus_layer` / `reconcile_promoted_focus_layer`) read the
/// boolean/Option flag that decides ownership *before* the owner is pushed —
/// so that state cannot move into the owner without duplicating it.
///
/// When any kind is on top, `input_captured_by_overlay()` is `true` for the
/// rest of the frame: `dispatch_plugin_key_events` does not run, and the top
/// owner's `handle_key` (called before its `draw`) gets first access to the
/// frame's keyboard input. Global keybinds (Cmd+Q, Cmd+W, Cmd+Shift+A) are
/// handled in `keys::poll_actions`, which always runs (see
/// `src/app/input_router.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FocusKind {
    ApprovalBanner,
    ConfirmClose,
    UnsavedChanges,
    CommandPalette,
    RenamePane,
    /// Context naming overlay.
    ContextRename,
    /// Context description editor overlay.
    ContextDescription,
    /// Quick note compose modal (text input phase).
    QuickNote,
    /// Shared text-input overlay for context roots.
    TextInput,
    /// Close-context confirmation dialog with pane inventory and dissolve option.
    ContextCloseConfirm,
    /// Capability consent modal for a focused WASM pane.
    /// Promoted to the focus stack when the focused pane has pending prompts,
    /// so the modal renders in step 2 of `update()` with exclusive keyboard
    /// ownership — before `dispatch_plugin_key_events` can steal Escape.
    CapabilityModal,
    /// Host event-subscription consent modal. Promoted when a CLI/MCP agent's
    /// subscribe request hit the broker's `Ask` decision and is parked in
    /// `pending_event_consents`, so the Allow/Always/Deny modal owns the
    /// keyboard before `dispatch_plugin_key_events` can steal Enter/Escape.
    EventConsent,
    /// Pre-launch review for raw `.wasm` path opens. Promoted before the pane is
    /// spawned so link-time host imports are remembered before wasmtime links.
    RawWasmReview,
    /// Notes picker overlay: lists workspace notes sorted by mtime, opens selected in focused text-editor.
    NotesPicker,
    Changelog,
    /// Keyboard shortcuts sheet (Cmd+/). A focus layer so Esc reaches it
    /// before the focused pane can consume the key (stint 1261).
    Shortcuts,
    /// The Attention Queue list or its Decision Overlay. Not a modal owner:
    /// its keys are routed after host chords, by the queue's own handlers,
    /// while it is the top (stint 1391).
    AttentionQueue,
}

impl FocusKind {
    /// Stable name for logging and test assertions.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ApprovalBanner => "ApprovalBanner",
            Self::ConfirmClose => "ConfirmClose",
            Self::UnsavedChanges => "UnsavedChanges",
            Self::CommandPalette => "CommandPalette",
            Self::RenamePane => "RenamePane",
            Self::ContextRename => "ContextRename",
            Self::ContextDescription => "ContextDescription",
            Self::QuickNote => "QuickNote",
            Self::TextInput => "TextInput",
            Self::ContextCloseConfirm => "ContextCloseConfirm",
            Self::CapabilityModal => "CapabilityModal",
            Self::EventConsent => "EventConsent",
            Self::RawWasmReview => "RawWasmReview",
            Self::NotesPicker => "NotesPicker",
            Self::Changelog => "Changelog",
            Self::Shortcuts => "Shortcuts",
            Self::AttentionQueue => "AttentionQueue",
        }
    }

    /// Map this identity to its stateless modal [`FocusOwner`] token, or
    /// `None` for the Attention Queue, which is no modal owner. The token
    /// carries no data — it only names which `PlexiApp` overlay methods this
    /// frame's keyboard/render dispatch should call.
    pub(crate) fn owner(self) -> Option<&'static dyn FocusOwner> {
        Some(match self {
            Self::ApprovalBanner => &ApprovalBannerOwner,
            Self::ConfirmClose => &ConfirmCloseOwner,
            Self::UnsavedChanges => &UnsavedChangesOwner,
            Self::CommandPalette => &CommandPaletteOwner,
            Self::RenamePane => &RenamePaneOwner,
            Self::ContextRename => &ContextRenameOwner,
            Self::ContextDescription => &ContextDescriptionOwner,
            Self::QuickNote => &QuickNoteOwner,
            Self::TextInput => &TextInputOwner,
            Self::ContextCloseConfirm => &ContextCloseConfirmOwner,
            Self::CapabilityModal => &CapabilityModalOwner,
            Self::EventConsent => &EventConsentOwner,
            Self::RawWasmReview => &RawWasmReviewOwner,
            Self::NotesPicker => &NotesPickerOwner,
            Self::Changelog => &ChangelogOwner,
            Self::Shortcuts => &ShortcutsOwner,
            Self::AttentionQueue => return None,
        })
    }
}

/// One overlay's keyboard + render contract. The top of `PlexiApp.focus_stack`
/// names the active owner via its [`FocusKind`]; `FocusKind::owner()` maps it
/// to the corresponding `&'static dyn FocusOwner`, and `update()` dispatches
/// this frame's keyboard input and the overlay render through these methods
/// instead of two 15-arm matches.
///
/// Owners are stateless unit structs: every overlay's working state (buffers,
/// queues, `ContextCloseState`, ...) stays on `PlexiApp`, which the trait
/// methods reach through the `&mut PlexiApp` parameter. This is a deliberate
/// consequence of the reconcile-from-flags model — the flag that decides
/// whether an overlay owns focus is read on `PlexiApp` every frame *before* the
/// owner is pushed, so the state cannot live inside the owner without being
/// duplicated. Extracting it would require inverting that model (owner owns the
/// state, no per-frame reconcile), a larger redesign out of this stint's scope.
pub(crate) trait FocusOwner {
    /// Handle this frame's owned keyboard input, before any render pass. Most
    /// owners ignore `ctx`; it is part of the signature so an owner that must
    /// reach egui state before reading keys can.
    fn handle_key(
        &self,
        app: &mut PlexiApp,
        ctx: &egui::Context,
        input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition;

    /// Render the overlay (visual only — key reads already happened in
    /// `handle_key`). Returns any commands the render produced; only the
    /// notification modal emits any, the rest return an empty vec.
    fn draw(
        &self,
        app: &mut PlexiApp,
        ctx: &egui::Context,
    ) -> Vec<crate::app::view_trait::ViewCommand>;
}

/// Define the stateless owner tokens whose `handle_key` returns a
/// `KeyDisposition` and whose `draw` produces no commands — the common shape for
/// most overlays. The exceptions (the notification modal's command-returning
/// draw, and the notes picker's forced `Passthrough`) are written out by hand
/// below.
macro_rules! focus_owner_tokens {
    ($( $kind:ident => $token:ident { key: $key_fn:ident, draw: $draw_fn:ident } ),* $(,)?) => {
        $(
            pub(crate) struct $token;
            impl FocusOwner for $token {
                fn handle_key(
                    &self,
                    app: &mut PlexiApp,
                    _ctx: &egui::Context,
                    input: &mut crate::app::input_router::PlexiInput,
                ) -> crate::app::view_trait::KeyDisposition {
                    app.$key_fn(input)
                }
                fn draw(
                    &self,
                    app: &mut PlexiApp,
                    ctx: &egui::Context,
                ) -> Vec<crate::app::view_trait::ViewCommand> {
                    app.$draw_fn(ctx);
                    Vec::new()
                }
            }
        )*
    };
}

focus_owner_tokens! {
    UnsavedChanges => UnsavedChangesOwner { key: unsaved_changes_handle_key, draw: draw_unsaved_changes },
    Changelog => ChangelogOwner { key: changelog_handle_key, draw: draw_changelog_overlay },
    Shortcuts => ShortcutsOwner { key: shortcuts_handle_key, draw: draw_shortcuts_overlay },
    ApprovalBanner => ApprovalBannerOwner { key: approval_handle_key, draw: approval_focus_draw },
    ConfirmClose => ConfirmCloseOwner { key: confirm_close_handle_key, draw: draw_confirm_close },
    RenamePane => RenamePaneOwner { key: rename_pane_handle_key, draw: draw_rename_pane_overlay },
    ContextRename => ContextRenameOwner { key: context_rename_handle_key, draw: draw_rename_context_overlay },
    ContextDescription => ContextDescriptionOwner { key: context_description_handle_key, draw: draw_edit_description_overlay },
    QuickNote => QuickNoteOwner { key: quick_note_handle_key, draw: draw_quick_note_modal },
    TextInput => TextInputOwner { key: text_input_handle_key, draw: draw_text_input_overlay },
    ContextCloseConfirm => ContextCloseConfirmOwner { key: context_close_confirm_handle_key, draw: draw_context_close_confirm },
    CapabilityModal => CapabilityModalOwner { key: capability_modal_handle_key, draw: draw_capability_modal },
    EventConsent => EventConsentOwner { key: event_consent_handle_key, draw: draw_event_consent_modal },
    RawWasmReview => RawWasmReviewOwner { key: raw_wasm_review_handle_key, draw: draw_raw_wasm_review_modal },
}

/// Command palette: `PlexiApp::route_palette_input` routed its share of the
/// delivery in arrival order at the start of the pass (stint 1391), so
/// `input` is always empty here and nothing goes back.
pub(crate) struct CommandPaletteOwner;
impl FocusOwner for CommandPaletteOwner {
    fn handle_key(
        &self,
        _app: &mut PlexiApp,
        _ctx: &egui::Context,
        _input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        crate::app::view_trait::KeyDisposition::Consumed
    }
    fn draw(
        &self,
        app: &mut PlexiApp,
        ctx: &egui::Context,
    ) -> Vec<crate::app::view_trait::ViewCommand> {
        app.draw_command_palette(ctx);
        Vec::new()
    }
}

/// Notes picker — its handler drives selection but never claims the key, so the
/// key still reaches the focused text-editor pane (forced `Passthrough`).
pub(crate) struct NotesPickerOwner;
impl FocusOwner for NotesPickerOwner {
    fn handle_key(
        &self,
        app: &mut PlexiApp,
        ctx: &egui::Context,
        input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        app.notes_picker_handle_key(input);
        app.notes_picker_flush_copy(ctx);
        crate::app::view_trait::KeyDisposition::Passthrough
    }
    fn draw(
        &self,
        app: &mut PlexiApp,
        ctx: &egui::Context,
    ) -> Vec<crate::app::view_trait::ViewCommand> {
        app.draw_notes_picker(ctx);
        Vec::new()
    }
}

/// A single pane entry shown in the context-close confirmation dialog.
#[derive(Clone, Debug)]
pub(crate) struct ContextCloseItem {
    pub kind: &'static str,
    pub name: String,
}

/// The pane a single-pane "Close pane?" dialog is about (stint 1491).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloseConfirmTarget {
    pub pane: u64,
    /// The pane's name as the dialog shows it.
    pub label: String,
    /// Cmd+W is tied to focus. An explicit picker row is tied to its pane id.
    pub focus_bound: bool,
}

/// State for the context-close confirmation dialog.
#[derive(Clone, Debug)]
pub(crate) struct ContextCloseState {
    pub context_id: u64,
    pub context_name: String,
    pub items: Vec<ContextCloseItem>,
    /// True when a Portal tile in the active window targets this context —
    /// exactly `dissolve_portal`'s precondition. False for a top-level
    /// context, where dissolving early-returns and does nothing, so the
    /// confirm modal must not offer the action at all.
    pub can_dissolve: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingRawWasmLaunch {
    /// Fresh per review (stint 1498); the consent guard arms on it.
    pub request_id: u64,
    /// The owner the component resolved to when the review was queued. The
    /// start re-resolves and must find the same owner (stint 1398).
    pub plugin_id: String,
    /// The launch intent: this component, opened by path.
    pub wasm_path: PathBuf,
    /// The scope the reviewed imports are granted for.
    pub workspace_root: PathBuf,
    /// The imports the person reviews; recorded only inside an admitted start.
    pub missing_capabilities: Vec<String>,
    pub launch_args: Vec<String>,
}

/// Pane metadata snapshot used for both journal checkpoints and event emission.
pub(crate) struct PaneMetadata {
    pub pane_id: u64,
    pub context_name: String,
    pub context_description: String,
    pub context_root: Option<String>,
    pub cwd: Option<String>,
    pub pty_title: Option<String>,
    pub pane_name: Option<String>,
    pub plugin_type_id: Option<String>,
}

impl PlexiApp {
    /// Collect metadata for the pane at `tile_id` in the window identified by
    /// stable `window_id`. Returns `None` if the window or tile is missing.
    pub(super) fn collect_pane_metadata(
        &self,
        window_id: u64,
        tile_id: egui_tiles::TileId,
    ) -> Option<PaneMetadata> {
        use egui_tiles::Tile;
        let win = self.windows.iter().find(|w| w.window_id == window_id)?;
        let pane_id = match win.tree.tiles.get(tile_id) {
            Some(Tile::Pane(id)) => *id,
            _ => return None,
        };
        let pane = win.panes.get(&pane_id)?;
        let context_name = self.context_name_for(win.context_id);
        let context_description = self.context_description_for(win.context_id);
        let context_root = self
            .context_root_for(win.context_id)
            .map(|p| p.to_string_lossy().into_owned());

        let (cwd, pty_title, pane_name, plugin_type_id) = match pane {
            crate::host::pane::Pane::Terminal(t) => {
                let cwd = crate::host::shell::get_pid_cwd(t.backend.child_pid())
                    .map(|p| p.to_string_lossy().into_owned());
                (cwd, t.pty_title.clone(), t.name.clone(), None)
            }
            crate::host::pane::Pane::View(a) => {
                let cwd = Some(a.workspace_root.to_string_lossy().into_owned());
                let type_id = Some(a.manifest_id.clone());
                (cwd, None, None, type_id)
            }
            crate::host::pane::Pane::Portal(_) => (None, None, None, None),
        };

        Some(PaneMetadata {
            pane_id,
            context_name,
            context_description,
            context_root,
            cwd,
            pty_title,
            pane_name,
            plugin_type_id,
        })
    }

    /// Quit-path flush of every live Python runtime's pending admission
    /// counts (stint 1386); `exit_host` ends in `_exit`, so `Drop` never runs
    /// for them.
    pub(crate) fn flush_admission_summaries(&self) {
        let mut runtimes = 0;
        for win in &self.windows {
            for pane in win.panes.values() {
                if let Some(view) = pane.as_view() {
                    if let crate::host::pane::ViewRuntime::Python(python) = &view.runtime {
                        python.flush_admission_summaries();
                        runtimes += 1;
                    }
                }
            }
        }
        log::info!("quit: flushed admission summaries for {runtimes} plugin runtimes");
    }

    /// Bank the focus segment that was still open when the host was told to
    /// quit, and with it clear the focus journal. Every quit path calls this:
    /// a path that skips it leaves the journal on disk, and the next startup
    /// reads that as a crash and emits a `crash_recovery` segment whose
    /// duration is really the time the host spent *not running*.
    pub(crate) fn bank_final_focus_segment(&self) {
        let Some((window_id, tile_id)) = self.last_logged_focus else {
            // Nothing was focused, so there is no segment to close — but a
            // journal from an earlier segment may still be on disk.
            crate::app::focus_journal::clear_journal(&self.focus_journal_path);
            return;
        };
        let duration_secs = self
            .focus_started_at
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        log::info!("focus_changed: shutdown — banking final session duration_secs={duration_secs}");
        self.emit_focus_changed_for_tile(
            window_id,
            tile_id,
            duration_secs,
            FocusSegmentReason::Shutdown,
        );
    }

    /// Collect metadata and emit a `FocusChanged` event. Called when the
    /// focused pane changes and on shutdown. Clears the focus journal on clean
    /// transitions so crash-recovery only fires if the process was killed.
    pub(super) fn emit_focus_changed_for_tile(
        &self,
        window_id: u64,
        tile_id: egui_tiles::TileId,
        duration_secs: u64,
        reason: FocusSegmentReason,
    ) {
        let Some(meta) = self.collect_pane_metadata(window_id, tile_id) else {
            return;
        };

        log::info!(
            "focus_changed: pane_id={} reason={} context={:?} context_root={:?} duration_secs={duration_secs} plugin_type_id={:?}",
            meta.pane_id,
            reason.as_str(),
            meta.context_name,
            meta.context_root,
            meta.plugin_type_id,
        );
        // On a clean close the journal is no longer needed — delete it so we
        // don't emit a spurious crash_recovery on the next startup.
        crate::app::focus_journal::clear_journal(&self.focus_journal_path);

        // `meta.context_root` is already resolved for the event body/Stats
        // (`collect_pane_metadata`); reuse it for routing instead of resolving
        // the origin a second time.
        let context_root = meta.context_root.clone().map(std::path::PathBuf::from);
        crate::host::event_log::emit_scoped(
            crate::host::event_log::HostEvent::FocusChanged {
                pane_id: meta.pane_id,
                context_name: meta.context_name,
                context_description: meta.context_description,
                context_root: meta.context_root,
                cwd: meta.cwd,
                pty_title: meta.pty_title,
                pane_name: meta.pane_name,
                plugin_type_id: meta.plugin_type_id,
                reason: Some(reason.as_str().to_string()),
                duration_secs,
                timestamp: crate::host::event_log::now_timestamp(),
            },
            context_root.as_deref(),
        );
    }

    /// Write (or overwrite) the focus journal checkpoint for the pane currently
    /// in focus. The journal records the segment start time plus a `last_checkpoint_at`
    /// so crash recovery can compute duration to now.
    ///
    /// `segment_start` is the `Instant` when this focus segment began. We convert
    /// it to a wall-clock ISO timestamp by subtracting elapsed time from now.
    pub(super) fn write_focus_journal_checkpoint(
        &self,
        window_id: u64,
        tile_id: egui_tiles::TileId,
        segment_start: std::time::Instant,
    ) {
        let Some(meta) = self.collect_pane_metadata(window_id, tile_id) else {
            return;
        };

        // Convert Instant → wall clock by anchoring to SystemTime::now().
        let elapsed_since_start = segment_start.elapsed();
        let started_at_wall = std::time::SystemTime::now()
            .checked_sub(elapsed_since_start)
            .unwrap_or(std::time::SystemTime::now());

        let entry = crate::app::focus_journal::FocusJournalEntry {
            pane_id: meta.pane_id,
            context_name: meta.context_name,
            context_description: meta.context_description,
            context_root: meta.context_root,
            cwd: meta.cwd,
            pty_title: meta.pty_title,
            pane_name: meta.pane_name,
            plugin_type_id: meta.plugin_type_id,
            started_at: crate::platform::clock::iso_z(started_at_wall),
            last_checkpoint_at: crate::platform::clock::iso_z(std::time::SystemTime::now()),
        };
        crate::app::focus_journal::write_checkpoint(&self.focus_journal_path, &entry);
    }

    /// Per-pane presence a Python guest should currently believe: visible when
    /// its window is the active one, the host window is not hidden, the tree
    /// atlas is closed, the tile is on screen (active tabs, not hidden) and no
    /// other tile is zoomed over it; focused when it is also the active
    /// context's focused pane and the OS window has focus. Modal overlays do
    /// not change focus here.
    fn python_pane_presence(
        &self,
        window_index: usize,
        pane_id: u64,
        window_hidden: bool,
        os_focused: bool,
        active_focused: Option<u64>,
    ) -> crate::host::wasm_python::PanePresence {
        let hidden = crate::host::wasm_python::PanePresence::default();
        let window = &self.windows[window_index];
        let Some(tile) = window.tree.tiles.find_pane(&pane_id) else {
            return hidden;
        };
        let on_screen = window_index == self.active_window
            && !window_hidden
            && self.zoom.level == crate::app::zoom::ZoomLevel::Columns
            && window.panes.contains_key(&pane_id)
            && window.tree.active_tiles().contains(&tile)
            && window.zoomed_pane.is_none_or(|zoomed| zoomed == tile);
        crate::host::wasm_python::PanePresence {
            visible: on_screen,
            focused: on_screen && os_focused && active_focused == Some(pane_id),
        }
    }

    /// Deliver focus and visibility transitions to every Python view pane.
    /// Called from `App::logic` so it also runs while the window is occluded.
    pub(super) fn sync_python_pane_presence(&mut self, ctx: &egui::Context) {
        let window_hidden = ctx.input(|i| i.viewport().visible()) == Some(false);
        let os_focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        let active_focused = self.active_focused_pane_id();
        let mut targets = Vec::new();
        for (window_index, window) in self.windows.iter().enumerate() {
            for (&pane_id, pane) in window.panes.iter() {
                if matches!(
                    pane.as_view().map(|app| &app.runtime),
                    Some(crate::host::pane::ViewRuntime::Python(_))
                ) {
                    targets.push((
                        window_index,
                        pane_id,
                        self.python_pane_presence(
                            window_index,
                            pane_id,
                            window_hidden,
                            os_focused,
                            active_focused,
                        ),
                    ));
                }
            }
        }
        for (window_index, pane_id, presence) in targets {
            if let Some(crate::host::pane::ViewRuntime::Python(python)) = self.windows[window_index]
                .panes
                .get_mut(&pane_id)
                .and_then(|pane| pane.as_view_mut())
                .map(|app| &mut app.runtime)
            {
                python.sync_presence(pane_id, presence);
            }
        }
    }

    pub(crate) fn current_focus_target(&self) -> Option<(u64, egui_tiles::TileId)> {
        self.windows
            .get(self.active_window)
            .and_then(|win| win.focused_pane.map(|tile| (win.window_id, tile)))
    }

    pub(crate) fn reconcile_focus_logging(
        &mut self,
        heartbeat_interval: Duration,
    ) -> FocusLogOutcome {
        let current_focus = self.current_focus_target();
        let now = std::time::Instant::now();

        if current_focus != self.last_logged_focus {
            let had_previous_focus = self.last_logged_focus.is_some();
            if let Some((window_id, tile_id)) = self.last_logged_focus {
                let duration_secs = self
                    .focus_started_at
                    .and_then(|started| now.checked_duration_since(started))
                    .map(|elapsed| elapsed.as_secs())
                    .unwrap_or(0);
                self.emit_focus_changed_for_tile(
                    window_id,
                    tile_id,
                    duration_secs,
                    FocusSegmentReason::PaneSwitch,
                );
            }
            self.last_logged_focus = current_focus;
            self.focus_started_at = current_focus.map(|_| now);
            if let Some(pane_id) = self.fleet_focused_pane() {
                self.record_agent_interaction(pane_id, "focus");
            }
            // Start a journal checkpoint for the new focus segment.
            if let Some((window_id, tile_id)) = current_focus {
                self.write_focus_journal_checkpoint(window_id, tile_id, now);
            }
            return if had_previous_focus {
                FocusLogOutcome::Transition
            } else {
                FocusLogOutcome::Started
            };
        }

        let Some((window_id, tile_id)) = current_focus else {
            return FocusLogOutcome::Unchanged;
        };
        let Some(started_at) = self.focus_started_at else {
            self.focus_started_at = Some(now);
            return FocusLogOutcome::Started;
        };
        let Some(elapsed) = now.checked_duration_since(started_at) else {
            self.focus_started_at = Some(now);
            return FocusLogOutcome::Unchanged;
        };
        if elapsed < heartbeat_interval {
            return FocusLogOutcome::Unchanged;
        }

        // Heartbeat: update the journal checkpoint only — do NOT emit to events.jsonl.
        // Do NOT reset focus_started_at so the journal always records the full
        // segment start; crash recovery can then compute the true total duration.
        self.write_focus_journal_checkpoint(window_id, tile_id, started_at);
        FocusLogOutcome::Heartbeat
    }

    /// Returns `(view_active, keyboard_capture_active)` for the pane focused in
    /// the active window. `view_active` is true whenever the focused pane is
    /// running a plugin surface at all; `keyboard_capture_active` mirrors that
    /// pane's own declared `App::keyboard_capture()` (e.g. file-browser
    /// rename/quick-look mode, a CLI-backed plugin's Form view) — an advisory
    /// policy flag `keys::poll_actions` reads to suppress global shortcuts
    /// while the plugin owns text input. This is intentionally separate from
    /// `focus_stack`/`FocusKind`: overlay layers are exclusive (they block
    /// `dispatch_plugin_key_events` entirely), while plugin-declared capture must
    /// NOT block the plugin from still receiving its own keys — folding the two
    /// into one stack would make a plugin go deaf on the frame it starts
    /// capturing. Deduplicates what was previously an inline block
    /// re-computed at the `poll_actions` call site.
    pub(crate) fn focused_view_capture_state(&self) -> (bool, bool) {
        let context = &self.windows[self.active_window];
        let focused_pane = context.focused_pane.and_then(|tile_id| {
            if let Some(egui_tiles::Tile::Pane(pane_id)) = context.tree.tiles.get(tile_id) {
                context.panes.get(pane_id)
            } else {
                None
            }
        });
        let active = focused_pane
            .map(|pane| pane.as_view().is_some())
            .unwrap_or(false);
        let capture = if active {
            focused_pane
                .and_then(|p| p.as_view())
                .map(|a| a.runtime.keyboard_capture())
                .unwrap_or(false)
        } else {
            false
        };
        (active, capture)
    }

    pub(crate) fn focused_builtin_editor_captures_shortcuts(&self) -> bool {
        let context = &self.windows[self.active_window];
        context
            .focused_pane
            .and_then(|tile_id| match context.tree.tiles.get(tile_id) {
                Some(egui_tiles::Tile::Pane(pane_id)) => context.panes.get(pane_id),
                _ => None,
            })
            .and_then(|p| p.as_view())
            .is_some_and(|a| a.runtime.captures_editor_shortcuts())
    }

    /// Returns `true` when the current top focus layer is a non-critical modal
    /// that QuickNote (Cmd+0) is allowed to dismiss and replace.
    ///
    /// Critical modals (`ConfirmClose`, `CapabilityModal`, `ContextCloseConfirm`)
    /// require explicit user acknowledgement and must NOT be preempted.
    /// Non-critical modals (`NotificationModal`, `CommandPalette`) can be safely
    /// dismissed so QuickNote can open on top.
    pub(crate) fn is_quick_note_preemptable(&self) -> bool {
        self.focus_stack.top() == Some(FocusKind::CommandPalette)
    }

    /// Dismiss the current non-critical modal so QuickNote can open on top.
    /// Only call after `is_quick_note_preemptable()` returns `true`.
    pub(crate) fn dismiss_preemptable_modal(&mut self) {
        if self.focus_stack.top() == Some(FocusKind::CommandPalette) {
            log::info!("quick_note: dismissing CommandPalette to open QuickNote");
            self.close_command_palette();
            self.focus_stack.dismiss(FocusKind::CommandPalette);
        }
    }

    /// True when a host overlay surface owns keyboard input: any modal on the
    /// focus stack or another host overlay. Thin wrapper over
    /// [`Self::overlay_surface`] (stint 0429) — the one derivation of overlay
    /// ownership. Used by `update()` to keep key events away from panes.
    pub(crate) fn input_captured_by_overlay(&self) -> bool {
        self.overlay_surface().is_some()
    }

    /// Open a focus layer on top. Idempotent — if the same layer is already
    /// on top, its opening stands. Callers should pair with `pop_focus_layer`.
    pub(crate) fn push_focus_layer(&mut self, layer: FocusKind) {
        self.focus_stack.open(layer, None);
    }

    /// Pop the given layer if it's currently on top. No-op otherwise; this
    /// prevents out-of-order pops from corrupting the stack.
    pub(crate) fn pop_focus_layer(&mut self, layer: &FocusKind) {
        if self.focus_stack.top() == Some(*layer) {
            self.focus_stack.dismiss(*layer);
        }
    }

    /// Shared reconciliation for a plain boolean-backed focus layer: push it
    /// when `should_own` becomes true and it isn't already in the stack, pop
    /// it (via `retain`, so a stale entry buried under something else is still
    /// removed) when `should_own` goes false. Every non-promoting `sync_*`
    /// function is a one-line call to this — see `FocusKind` doc comment for
    /// why this replaces 11 near-identical bodies instead of dyn dispatch.
    pub(crate) fn reconcile_focus_layer(&mut self, layer: FocusKind, should_own: bool) {
        let has_layer = self.focus_stack.contains(&layer);
        if should_own && !has_layer {
            self.push_focus_layer(layer);
        } else if !should_own && has_layer {
            log::info!("focus: {} layer removed by sync", layer.name());
            self.focus_stack.dismiss(layer);
        }
    }

    /// Shared reconciliation for a "promoted" focus layer: a queue-backed
    /// overlay (capability prompts, event consents, raw-wasm review) that
    /// must jump back to the top of the stack even if another layer pushed on
    /// top of it while it was buried, not just toggle membership.
    fn reconcile_promoted_focus_layer(&mut self, layer: FocusKind, should_own: bool) {
        let has_layer = self.focus_stack.contains(&layer);
        let is_top = self.focus_stack.top() == Some(layer);
        if should_own && !is_top {
            log::info!("focus: {} promoted to top", layer.name());
            if !self.focus_stack.promote(layer) {
                self.push_focus_layer(layer);
            }
        } else if !should_own && has_layer {
            log::info!("focus: {} layer released", layer.name());
            self.focus_stack.dismiss(layer);
        }
    }

    /// Reconcile the focus stack with the notification modal visibility. Called
    /// once per frame — the modal can open/close from many paths (arrival,
    /// Cmd+Shift+A, queue drains to empty mid-frame), so the source of truth is
    /// `show_notification_modal && !pending_notifications.is_empty()`.
    /// Read `confirm_quit` from the config tunnel. Defaults to `true` so
    /// users get the safer triple-tap behavior unless they explicitly opt out.
    pub(crate) fn confirm_quit(&self) -> bool {
        self.config.confirm_quit.unwrap_or(true)
    }

    /// Read `confirm_close` from the config tunnel. Defaults to `false` so
    /// pane close is instant unless the user explicitly enables the dialog.
    pub(crate) fn confirm_close(&self) -> bool {
        self.config.confirm_close.unwrap_or(false)
    }

    /// If the currently focused pane is a plugin with a non-empty nav stack,
    /// emit `PlexiEvent::NavBack` to it and return `true`. Returns `false`
    /// when there is no nav-active focused pane (caller may fall back to
    /// default behaviour such as closing the pane or cycling tabs).
    pub(crate) fn try_nav_back_focused(&mut self) -> bool {
        let active = self.active_window;
        let active_ctx = &self.windows[active];

        // Read nav state under shared borrow first.
        let nav_result = active_ctx.focused_pane.and_then(|tile_id| {
            if let Some(egui_tiles::Tile::Pane(pane_id)) = active_ctx.tree.tiles.get(tile_id) {
                active_ctx.panes.get(pane_id).and_then(|pane| {
                    pane.as_view().and_then(|app| {
                        if app.runtime.nav_stack_depth() > 0 {
                            Some((*pane_id, app.runtime.nav_back_view_id()))
                        } else {
                            None
                        }
                    })
                })
            } else {
                None
            }
        });

        if let Some((pane_id, view_id)) = nav_result {
            if let Some(pane) = self.windows[active].panes.get_mut(&pane_id) {
                if let Some(app) = pane.as_view_mut() {
                    app.runtime
                        .queue_outbound_event(plexi_protocol::PlexiEvent::NavBack { view_id });
                }
            }
            true
        } else {
            false
        }
    }

    pub(crate) fn push_focus_history(
        &mut self,
        window_id: u64,
        old_focus: Option<egui_tiles::TileId>,
    ) {
        if self.navigating_history {
            return;
        }
        let Some(tile_id) = old_focus else { return };
        self.pane_focus_history.push((window_id, tile_id));
        if self.pane_focus_history.len() > self.focus_history_depth {
            self.pane_focus_history.remove(0);
        }
        self.pane_focus_future.clear();
        log::info!(
            "focus_history: recorded window={window_id} tile={tile_id:?} history_len={}",
            self.pane_focus_history.len()
        );
    }

    /// Step backward through pane focus history (Cmd+[).
    /// Skips stale entries where the window or tile no longer exists.
    pub(crate) fn step_focus_history_back(&mut self) {
        self.navigating_history = true;
        loop {
            let Some((window_id, tile_id)) = self.pane_focus_history.pop() else {
                log::info!("focus_history: back exhausted");
                self.navigating_history = false;
                return;
            };
            let window_idx = self.windows.iter().position(|w| w.window_id == window_id);
            let Some(idx) = window_idx else {
                log::info!("focus_history: skipping stale entry window={window_id} tile={tile_id:?} (window gone)");
                continue;
            };
            if self.windows[idx].tree.tiles.get(tile_id).is_none() {
                log::info!("focus_history: skipping stale entry window={window_id} tile={tile_id:?} (tile gone)");
                continue;
            };
            let ctx_id = self.windows[idx].context_id;
            self.save_minimap_before_context_navigation(ctx_id);

            // Save current focus to future stack before navigating.
            let current_window_id = self.windows[self.active_window].window_id;
            if let Some(current_tile) = self.windows[self.active_window].focused_pane {
                self.pane_focus_future
                    .push((current_window_id, current_tile));
                if self.pane_focus_future.len() > self.focus_history_depth {
                    self.pane_focus_future.remove(0);
                }
            }
            self.windows[idx].navigate_to(tile_id);
            self.active_window = idx;
            // Sync sidebar: router active must match the context of the window we navigated to.
            if let Some(ctx_idx) = self.router.position(|c| c.context_id == ctx_id) {
                self.router.set_active(ctx_idx);
                self.reload_config_for_active_context();
            }
            self.context_active_window.insert(ctx_id, window_id);
            self.restore_minimap_for_context(ctx_id);
            log::info!(
                "focus_history: back — to window={window_id} tile={tile_id:?} ctx={ctx_id} minimap_visible={} history_len={}",
                self.minimap.visible,
                self.pane_focus_history.len()
            );
            break;
        }
        self.navigating_history = false;
    }

    /// Step forward through pane focus future (Cmd+]).
    /// Skips stale entries where the window or tile no longer exists.
    pub(crate) fn step_focus_history_forward(&mut self) {
        self.navigating_history = true;
        loop {
            let Some((window_id, tile_id)) = self.pane_focus_future.pop() else {
                log::info!("focus_history: forward exhausted");
                self.navigating_history = false;
                return;
            };
            let window_idx = self.windows.iter().position(|w| w.window_id == window_id);
            let Some(idx) = window_idx else {
                log::info!("focus_history: skipping stale entry window={window_id} tile={tile_id:?} (window gone)");
                continue;
            };
            if self.windows[idx].tree.tiles.get(tile_id).is_none() {
                log::info!("focus_history: skipping stale entry window={window_id} tile={tile_id:?} (tile gone)");
                continue;
            };
            let ctx_id = self.windows[idx].context_id;
            self.save_minimap_before_context_navigation(ctx_id);

            // Save current focus to history stack before navigating.
            let current_window_id = self.windows[self.active_window].window_id;
            if let Some(current_tile) = self.windows[self.active_window].focused_pane {
                self.pane_focus_history
                    .push((current_window_id, current_tile));
                if self.pane_focus_history.len() > self.focus_history_depth {
                    self.pane_focus_history.remove(0);
                }
            }
            self.windows[idx].navigate_to(tile_id);
            self.active_window = idx;
            // Sync sidebar: router active must match the context of the window we navigated to.
            if let Some(ctx_idx) = self.router.position(|c| c.context_id == ctx_id) {
                self.router.set_active(ctx_idx);
                self.reload_config_for_active_context();
            }
            self.context_active_window.insert(ctx_id, window_id);
            self.restore_minimap_for_context(ctx_id);
            log::info!(
                "focus_history: forward — to window={window_id} tile={tile_id:?} ctx={ctx_id} minimap_visible={} future_len={}",
                self.minimap.visible,
                self.pane_focus_future.len()
            );
            break;
        }
        self.navigating_history = false;
    }

    fn save_minimap_before_context_navigation(&mut self, target_ctx_id: u64) {
        let old_ctx_id = self.windows[self.active_window].context_id;
        if old_ctx_id != target_ctx_id {
            self.context_active_window
                .insert(old_ctx_id, self.windows[self.active_window].window_id);
        }
        self.minimap_visible_per_context
            .insert(old_ctx_id, self.minimap.visible);
    }

    fn restore_minimap_for_context(&mut self, ctx_id: u64) {
        let page_count = self
            .windows
            .iter()
            .filter(|w| w.context_id == ctx_id)
            .count();
        self.minimap.visible = self
            .minimap_visible_per_context
            .get(&ctx_id)
            .copied()
            .unwrap_or(page_count > 1);
    }

    /// Re-read configuration from disk and apply changes that can take
    /// effect without a restart (theme, font size, notification settings,
    /// confirmation toggles). Logs the reload so the user knows it worked.
    pub(crate) fn reload_config(&mut self) {
        self.reload_config_for_active_context();
    }

    /// Ensures the active context's `PluginRegistry` view exists (a cache hit
    /// after the first call — `RegistryViews` no longer needs a staleness
    /// comparison the way the old single shared `PluginRegistry` did, stint 0724
    /// Phase B) and reloads config for the active workspace. Registry views
    /// for OTHER contexts are resolved independently at their own point of
    /// use (`RegistryViews::view_for_context`); this only guarantees the
    /// active one is warm before config reload reads workspace-scoped keys.
    pub(crate) fn reload_config_for_active_context(&mut self) {
        let workspace = self.router.active().root.clone();
        self.reload_config_for_context(self.router.active().context_id, &workspace);
    }

    pub(crate) fn reload_config_for_context(&mut self, context_id: u64, workspace: &Path) {
        let _ = self.registries.view_for_context(context_id, &self.router);
        self.reload_config_for_workspace(Some(workspace));
    }

    pub(crate) fn reload_config_for_workspace(&mut self, active_workspace: Option<&Path>) {
        self.reload_config_inner(active_workspace, true);
    }

    pub(crate) fn reload_config_after_global_save(&mut self, root: &Path, key: &str) {
        self.reload_config_inner(Some(root), false);
        self.config_notice = None;
        self.report_config_shadows(root, Some(key), "Saved globally");
    }

    fn reload_config_inner(&mut self, active_workspace: Option<&Path>, report_shadows: bool) {
        let global_path = crate::config::config_path();
        let mut all_diags = crate::config::validate_from_path(&global_path);
        let workspace_path = active_workspace
            .map(crate::config::workspace_config_path)
            .filter(|path| *path != global_path);
        if let Some(path) = workspace_path {
            all_diags.extend(crate::config::validate_workspace_from_path(
                &global_path,
                &path,
            ));
            all_diags.extend(crate::config::validate_merged_key_bindings(
                &global_path,
                &path,
            ));
        }

        let has_errors = all_diags.iter().any(|d| d.is_error());

        let warnings: Vec<_> = all_diags.iter().filter(|d| !d.is_error()).collect();
        if !warnings.is_empty() {
            log::warn!("config: unknown keys found count={}", warnings.len());
        }

        if has_errors {
            let error_msg = all_diags
                .iter()
                .filter(|d| d.is_error())
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            let keep_current = all_diags.iter().any(|d| d.blocks_reload());
            log::error!(
                "config: errors on reload count={} keeping_current_config={keep_current}",
                all_diags.iter().filter(|d| d.is_error()).count()
            );
            if self.last_config_error.as_deref() == Some(error_msg.as_str()) {
                log::info!("config: errors unchanged since last reload, not re-notifying");
            } else {
                self.last_config_error = Some(error_msg.clone());
                let notify_id = crate::app::notifications::new_notify_id("config-error");
                self.enqueue_notification(
                    crate::app::notifications::NotifySource::HostInternal,
                    PendingNotification {
                        notify_id,
                        title: "Config Error".to_string(),
                        body: error_msg,
                        // A broken config is not a property of one context — it
                        // affects the whole workspace, so this stays the explicit
                        // global case rather than taking the shared default.
                        scope: plexi_protocol::NotifyScope::Global,
                        ..Default::default()
                    },
                );
            }
            // The loader skips invalid keys and applies the rest of the file.
            if keep_current {
                return;
            }
        } else {
            self.last_config_error = None;
        }

        let mut fresh = crate::config::PlexiConfig::load_with_workspace(active_workspace);
        // Plugin mode is a startup policy, never a partial live transition.
        fresh.core_only = self.config.core_only;

        // Log level — applies live; the fern filter reads it atomically per record.
        let new_level = fresh
            .log
            .as_ref()
            .and_then(|l| l.level_filter())
            .unwrap_or(log::LevelFilter::Info);
        if crate::platform::logging::set_level(new_level) {
            log::warn!("log: level changed to {new_level} (config reload)");
        }

        // Theme
        let theme_cfg = crate::ui::theme::resolve_theme_config(&fresh);
        let new_colors = crate::ui::theme::Colors::from_config(&theme_cfg);
        if self.colors != new_colors {
            self.colors = new_colors;
            let dark_mode = new_colors.is_dark();
            crate::ui::theme::setup_style(&self.ctx, &new_colors);
            let window_theme = if dark_mode {
                egui::SystemTheme::Dark
            } else {
                egui::SystemTheme::Light
            };
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::SetTheme(window_theme));
            log::info!("theme: set_window_theme dark_mode={dark_mode} (config reload)");
            self.broadcast_theme_event();
        }

        // Terminal theme
        let minimum_contrast = fresh.terminal_minimum_contrast();
        if (minimum_contrast - self.theme.minimum_contrast()).abs() > f32::EPSILON {
            log::info!("terminal: minimum_contrast={minimum_contrast} (config reload)");
        }
        self.theme = crate::ui::theme::terminal_theme(&theme_cfg, minimum_contrast);

        // Font size
        if let Some(size) = fresh.font_size {
            if (size - self.default_font_size).abs() > 0.01 {
                self.default_font_size = size;
            }
        }

        self.adopt_config_ui_scale(fresh.ui_scale);

        // Notifications
        self.notifications_enabled = fresh
            .notifications
            .as_ref()
            .and_then(|n| n.enabled)
            .unwrap_or(true);
        self.notifications_focus_mode = fresh
            .notifications
            .as_ref()
            .and_then(|n| n.focus_mode)
            .unwrap_or(false);
        self.notifications_sound = fresh.notifications.as_ref().and_then(|n| n.cue_sound());

        self.focus_history_depth = fresh.focus_history_depth.unwrap_or(100);

        // Replace the cached config
        self.config = fresh;
        self.key_bindings = crate::host::keys::build_key_bindings_with_user_keys(
            self.config.keybindings.as_ref(),
            self.config.keys.as_ref(),
        );
        self.binding_table = crate::host::keys::build_binding_table(&self.key_bindings);
        log::info!("keybindings: rebuilt after config reload");

        if report_shadows {
            self.config_notice = None;
            if let Some(root) = active_workspace {
                self.report_config_shadows(root, None, "Reloaded");
            }
        }
        log::info!(
            "Configuration reloaded from disk. active_workspace={}",
            active_workspace
                .map(|root| root.display().to_string())
                .unwrap_or_else(|| "<none>".to_string())
        );
    }

    pub(crate) fn report_config_shadows(&mut self, root: &Path, only: Option<&str>, prefix: &str) {
        self.config_notice = None;
        let shadows: Vec<_> = crate::config::workspace_config_shadows(root, only)
            .into_iter()
            .filter(|(key, _)| only.is_none_or(|wanted| key == wanted))
            .collect();
        if shadows.is_empty() {
            return;
        }
        log::info!(
            "config: workspace overrides {}",
            shadows
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let summary = shadows
            .iter()
            .take(3)
            .map(|(key, value)| format!("{key} ({value})"))
            .collect::<Vec<_>>()
            .join(", ");
        self.config_notice = Some((
            format!("{prefix}. This repo overrides {summary}."),
            std::time::Instant::now(),
        ));
    }

    pub(crate) fn draw_config_notice(&self, ctx: &egui::Context) {
        if let Some((message, at)) = &self.config_notice {
            let remaining = std::time::Duration::from_secs(5).saturating_sub(at.elapsed());
            if !remaining.is_zero() {
                crate::ui::toast::ToastShell::bottom("config_notice").show(
                    ctx,
                    &self.colors,
                    |ui| {
                        crate::ui::toast::toast_caption(ui, message, &self.colors);
                    },
                );
                ctx.request_repaint_after(
                    remaining + std::time::Duration::from_secs_f32(ctx.input(|i| i.predicted_dt)),
                );
            }
        }
    }

    /// Push the current host `Colors` to every running plugin as a `Theme` event.
    /// Called after `self.colors` is updated on config hot-reload.
    pub(crate) fn broadcast_theme_event(&mut self) {
        let event = plexi_protocol::PlexiEvent::Theme {
            colors: self.colors.to_theme_map(),
        };
        let mut delivered = 0;
        for window in &mut self.windows {
            for pane in window.panes.values_mut() {
                if let Some(app) = pane.as_view_mut() {
                    app.runtime.queue_outbound_event(event.clone());
                    delivered += 1;
                }
            }
        }
        log::info!("theme: broadcast Theme event to {delivered} running plugins");
    }

    pub(crate) fn ask_to_close_pane(&mut self, target: CloseConfirmTarget) {
        log::info!("close_confirm: asking pane={}", target.pane);
        self.pane_close_dialog = Some(target);
    }

    /// Reconcile the confirm-close focus layer with the dialogs it hosts: a
    /// pane's "Close pane?" and the quit coordinator's questions. The focus
    /// stack follows them deterministically each frame.
    pub(crate) fn sync_confirm_close_focus(&mut self) {
        self.dismiss_close_dialog_for_gone_pane();
        let wanted = self.confirm_close_wanted();
        self.reconcile_focus_layer(FocusKind::ConfirmClose, wanted);
    }

    /// Whether the confirm-close layer has a dialog to show.
    pub(crate) fn confirm_close_wanted(&self) -> bool {
        self.pane_close_dialog.is_some() || self.quit_coordinator.asks_user()
    }

    /// A single "Close pane?" whose pane was closed another way closes too,
    /// and says so (stint 1500). The multi-select close owns its own dialog.
    fn dismiss_close_dialog_for_gone_pane(&mut self) {
        if self.quit_coordinator.confirming_agents() || self.host.pane_close_batch().is_some() {
            return;
        }
        let Some(target) = self.pane_close_dialog.clone() else {
            return;
        };
        if self.find_pane_in_any_window(target.pane).is_some() {
            return;
        }
        log::info!(
            "close_confirm: pane={} closed another way; dialog dismissed",
            target.pane
        );
        self.pane_close_dialog = None;
        self.notify_close_target_gone(&target.label);
    }

    pub(crate) fn sync_unsaved_changes_focus(&mut self) {
        let wanted = self.focused_unsaved_changes().is_some();
        self.reconcile_promoted_focus_layer(FocusKind::UnsavedChanges, wanted);
    }

    fn focused_unsaved_changes(&self) -> Option<(u64, crate::ui::dialog::UnsavedChangesDialog)> {
        let id = self.focused_pane_id()?;
        let pane = self.windows[self.active_window].panes.get(&id)?.as_view()?;
        match &pane.runtime {
            crate::host::pane::ViewRuntime::Builtin(app) => {
                app.unsaved_changes_dialog().map(|dialog| (id, dialog))
            }
            _ => None,
        }
    }

    pub(crate) fn unsaved_changes_handle_key(
        &mut self,
        _input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        // ActionModal consumes shortcuts after the router gives the buffer back.
        crate::app::view_trait::KeyDisposition::Consumed
    }

    pub(crate) fn draw_unsaved_changes(&mut self, ctx: &egui::Context) {
        let Some((id, dialog)) = self.focused_unsaved_changes() else {
            return;
        };
        if let Some(choice) = dialog.show(ctx, &self.colors, self.synthetic_input_frame) {
            let resolved = self.windows[self.active_window]
                .panes
                .get_mut(&id)
                .and_then(|p| p.as_view_mut())
                .is_some_and(|pane| match &mut pane.runtime {
                    crate::host::pane::ViewRuntime::Builtin(app) => {
                        app.resolve_unsaved_changes(choice);
                        app.unsaved_changes_dialog().is_none()
                    }
                    _ => false,
                });
            if resolved {
                self.resolve_quit_editor(
                    id,
                    choice == crate::ui::dialog::UnsavedChangesChoice::Cancel,
                );
            }
        }
        // The complete input pass belongs to the modal, including paired Text
        // events and unrecognized shortcuts on the frame that resolves it.
        let mut input = crate::app::input_router::PlexiInput::take_from(ctx);
        input.clear();
    }

    pub(crate) fn sync_context_close_focus(&mut self) {
        self.reconcile_focus_layer(
            FocusKind::ContextCloseConfirm,
            self.pending_context_close.is_some(),
        );
    }

    /// Returns the `context_id` of the child context if the focused pane is a Portal tile.
    pub(crate) fn get_focused_portal_context_id(&self) -> Option<u64> {
        let win = &self.windows[self.active_window];
        let focused_tile = win.focused_pane?;
        let pane_id = match win.tree.tiles.get(focused_tile) {
            Some(egui_tiles::Tile::Pane(id)) => *id,
            _ => return None,
        };
        win.panes.get(&pane_id)?.portal_target()
    }

    /// Collect the pane inventory for a child context close dialog.
    pub(crate) fn build_context_close_state(&self, context_id: u64) -> ContextCloseState {
        let context_name = self
            .router
            .iter()
            .find(|c| c.context_id == context_id)
            .map(|c| c.name.to_string())
            .unwrap_or_default();

        let mut items = Vec::new();
        for win in &self.windows {
            if win.context_id != context_id {
                continue;
            }
            let mut pane_entries: Vec<_> = win.panes.iter().collect();
            pane_entries.sort_by_key(|(id, _)| *id);
            for (_, pane) in pane_entries {
                match pane {
                    crate::host::pane::Pane::Terminal(t) => {
                        let name = t
                            .name
                            .clone()
                            .or_else(|| t.pty_title.clone())
                            .unwrap_or_else(|| "Terminal".to_string());
                        items.push(ContextCloseItem {
                            kind: "Terminal",
                            name,
                        });
                    }
                    crate::host::pane::Pane::View(a) => {
                        items.push(ContextCloseItem {
                            kind: "Plugin",
                            name: a.name.clone(),
                        });
                    }
                    crate::host::pane::Pane::Portal(p) => {
                        let name = self
                            .router
                            .iter()
                            .find(|c| c.context_id == p.target_context_id)
                            .map(|c| c.name.to_string())
                            .unwrap_or_else(|| "Portal".to_string());
                        items.push(ContextCloseItem {
                            kind: "Context",
                            name,
                        });
                    }
                }
            }
        }

        let can_dissolve = self.context_has_portal(context_id);
        log::info!(
            "context_close: prompt ctx={context_id} name={context_name:?} panes={} can_dissolve={can_dissolve}",
            items.len(),
        );

        ContextCloseState {
            context_id,
            context_name,
            items,
            can_dissolve,
        }
    }

    /// Reconcile the command-palette focus layer with the palette picker's
    /// open state, the source of truth; the focus stack follows it.
    pub(crate) fn sync_command_palette_focus(&mut self) {
        let open = self.command_palette_open();
        self.reconcile_focus_layer(FocusKind::CommandPalette, open);
    }

    /// Every note currently open in an editor pane, across all windows, newest
    /// modification first. This is the command palette's note corpus — the
    /// palette is a switcher for what is already open, while the Cmd+O picker
    /// stays the browse-everything surface that scans every visible tier.
    ///
    /// The same note open in two panes yields one entry.
    pub(crate) fn open_note_entries(&self) -> Vec<crate::notes::NotePickerEntry> {
        let mut seen = std::collections::HashSet::new();
        let mut paths: Vec<PathBuf> = Vec::new();
        for win in &self.windows {
            let mut pane_entries: Vec<_> = win.panes.iter().collect();
            // Pane id order keeps the pre-sort deterministic when two notes
            // share an mtime.
            pane_entries.sort_by_key(|(id, _)| *id);
            for (_, pane) in pane_entries {
                let Some(app) = pane.as_view() else { continue };
                let crate::host::pane::ViewRuntime::Builtin(builtin) = &app.runtime else {
                    continue;
                };
                let Some(path) = builtin.open_note_path() else {
                    continue;
                };
                let identity = crate::app::text_editor_view::note_path_identity(path);
                if seen.insert(identity) {
                    paths.push(path.to_path_buf());
                }
            }
        }

        // Preserve the picker's newest-first ordering. One stat per open note,
        // not a directory walk.
        let mut with_mtime: Vec<(Option<std::time::SystemTime>, PathBuf)> = paths
            .into_iter()
            .map(|p| (std::fs::metadata(&p).and_then(|m| m.modified()).ok(), p))
            .collect();
        with_mtime.sort_by_key(|e| std::cmp::Reverse(e.0));

        with_mtime
            .into_iter()
            .filter_map(|(_, path)| crate::notes::NotePickerEntry::load(&path))
            .collect()
    }

    /// The pane whose live editor holds the note at `path`, in any window,
    /// matched by note identity on the native path (never a serialized,
    /// display-lossy spelling).
    pub(crate) fn find_open_note_pane(
        &self,
        path: &std::path::Path,
    ) -> Option<plexi_host_model::model::PaneId> {
        let identity = crate::app::text_editor_view::note_path_identity(path);
        self.windows.iter().find_map(|win| {
            let mut panes: Vec<_> = win.panes.iter().collect();
            panes.sort_by_key(|(id, _)| *id);
            panes.into_iter().find_map(|(id, pane)| {
                let crate::host::pane::ViewRuntime::Builtin(builtin) = &pane.as_view()?.runtime
                else {
                    return None;
                };
                let open = builtin.open_note_path()?;
                (crate::app::text_editor_view::note_path_identity(open) == identity).then_some(*id)
            })
        })
    }

    /// Navigate to a pane by id, updating both `focused_pane` on its window and
    /// `active_window`. Returns `true` if the pane was found.
    pub(crate) fn pane_navigate(&mut self, pane_id: u64) -> bool {
        // Read-only pass: find the window index, tile_id, and context_id before mutating.
        // Using iter() instead of iter_mut() so self.windows borrow ends before we call
        // push_focus_history (which needs &mut self).
        let found_read = self.windows.iter().enumerate().find_map(|(idx, win)| {
            win.tree
                .tiles
                .find_pane(&pane_id)
                .map(|tile_id| (idx, tile_id, win.context_id))
        });
        let Some((idx, tile_id, ctx_id)) = found_read else {
            log::warn!("notify:action: pane_navigate pane_id={pane_id} not found");
            return false;
        };
        // An explicit pane selection transfers input out of the pinned parent.
        // Otherwise host_input_owner keeps returning that parent even though
        // the destination window has selected its child tile.
        if let Some(parent) = self.conjoined_parent_focus.take() {
            log::info!("pane focus: leaving pinned parent={parent} for pane={pane_id}");
        }
        self.mark_agent_seen(pane_id);
        self.record_agent_interaction(pane_id, "focus");
        let old_focus = self.windows[self.active_window].focused_pane;
        let old_window_id = self.windows[self.active_window].window_id;
        // Clear any stale zoom on the destination window — a programmatic focus
        // redirect must not leave zoomed_pane pointing at a pane that is no longer focused.
        // Navigating to the zoomed pane itself (a drop or click on it) keeps
        // the zoom (stint 1481).
        if self.windows[idx]
            .zoomed_pane
            .is_some_and(|zoomed| zoomed != tile_id)
        {
            self.windows[idx].clear_zoom();
            log::info!("notify:action: pane_navigate cleared stale zoom on window={idx}");
        }
        self.save_minimap_before_context_navigation(ctx_id);
        // navigate_to sets focused_pane and activates the ancestor Tabs container.
        self.windows[idx].navigate_to(tile_id);
        self.push_focus_history(old_window_id, old_focus);
        let prev = self.active_window;
        self.active_window = idx;
        // Sync the router so the sidebar context switcher reflects the
        // new active context immediately (router.active_idx() drives the highlight).
        if let Some(ctx_idx) = self.router.position(|ctx| ctx.context_id == ctx_id) {
            self.router.set_active(ctx_idx);
            self.reload_config_for_active_context();
            self.context_active_window
                .insert(ctx_id, self.windows[idx].window_id);
            self.restore_minimap_for_context(ctx_id);
            log::info!(
                "notify:action: pane_navigate active_window {prev}→{idx} ctx_idx={ctx_idx} pane_id={pane_id} minimap_visible={}",
                self.minimap.visible
            );
        } else {
            log::warn!(
                "notify:action: pane_navigate active_window {prev}→{idx} pane_id={pane_id} ctx_id={ctx_id} not found in router"
            );
        }
        self.zoom.context_last_pane.insert(ctx_id, pane_id);
        let vp = self.active_strip_viewport();
        let (viewport_w, gap) = (vp.canvas_rect.width(), vp.gap);
        let strip = self.ensure_authoritative_strip(ctx_id);
        strip.focus_pane(pane_id);
        if let Some(col_idx) = strip.find_column_for_pane(pane_id) {
            strip.reveal_column_with_viewport(col_idx, viewport_w, gap);
        }
        self.sync_attention_queue();
        true
    }

    /// Reconcile the rename-pane focus layer with `renaming_pane`.
    pub(crate) fn sync_shortcuts_focus(&mut self) {
        self.reconcile_focus_layer(FocusKind::Shortcuts, self.show_shortcuts);
    }

    pub(crate) fn sync_rename_pane_focus(&mut self) {
        self.reconcile_focus_layer(FocusKind::RenamePane, self.renaming_pane.is_some());
    }

    /// Reconcile the context-rename overlay with its editing state.
    pub(crate) fn sync_context_rename_focus(&mut self) {
        let invalid = self.context_rename.as_ref().is_some_and(|edit| {
            self.router.active().context_id != edit.origin_id
                || !self
                    .router
                    .iter()
                    .any(|c| c.context_id == edit.target_id && !c.parked)
        });
        if invalid {
            self.cancel_context_rename("context changed or unavailable");
        }
        self.reconcile_focus_layer(FocusKind::ContextRename, self.context_rename.is_some());
    }

    /// Reconcile the text-input overlay focus layer with `text_overlay`.
    pub(crate) fn sync_text_input_focus(&mut self) {
        self.reconcile_focus_layer(FocusKind::TextInput, self.text_overlay.is_some());
    }

    /// Push/pop `FocusKind::CapabilityModal` based on whether the focused plugin
    /// pane has pending prompts. Called every frame (both before and after the
    /// overlay render block) so the layer tracks prompt state without polling
    /// lag.
    pub(crate) fn sync_capability_modal_focus(&mut self) {
        let should_own = self.focused_pane_has_pending_prompts();
        self.reconcile_promoted_focus_layer(FocusKind::CapabilityModal, should_own);
    }

    /// Promote/release the host event-consent modal layer to mirror
    /// `pending_event_consents`. A parked CLI/MCP subscribe consent must own the
    /// keyboard so Enter/Esc resolve it instead of leaking to the focused pane.
    pub(crate) fn sync_event_consent_focus(&mut self) {
        let should_own = !self.pending_event_consents.is_empty();
        self.reconcile_promoted_focus_layer(FocusKind::EventConsent, should_own);
    }

    pub(crate) fn sync_raw_wasm_review_focus(&mut self) {
        let should_own = !self.pending_raw_wasm_launches.is_empty();
        self.reconcile_promoted_focus_layer(FocusKind::RawWasmReview, should_own);
    }

    /// Returns true when the focused view pane has at least one pending prompt.
    ///
    /// `win.focused_pane` holds a `TileId`. After egui_tiles renders a bare-pane
    /// root for the first time it wraps that tile in a Container, so the stored
    /// TileId may now refer to a Container instead of a Pane. `find_pane_in_tile`
    /// descends through any Container layer to reach the actual pane.
    fn focused_pane_has_pending_prompts(&self) -> bool {
        let win = &self.windows[self.active_window];
        let focused_tile = match win.focused_pane {
            Some(t) => t,
            None => return false,
        };
        let pane_id = match Self::find_pane_in_tile(&win.tree, focused_tile) {
            Some(id) => id,
            None => return false,
        };
        match win.panes.get(&pane_id) {
            Some(crate::host::pane::Pane::View(view_pane)) => match &view_pane.runtime {
                crate::host::pane::ViewRuntime::Builtin(_) => false,
                crate::host::pane::ViewRuntime::Python(python) => {
                    python.has_pending_capability_prompt()
                }
                crate::host::pane::ViewRuntime::Wasm(wasm) => wasm.has_pending_capability_prompt(),
            },
            _ => false,
        }
    }

    /// Walk a tile tree node and return the first `PaneId` found within it.
    /// Handles the case where `tile_id` is a Container wrapping the actual pane
    /// (egui_tiles normalises bare-pane roots into containers on first render).
    pub(crate) fn find_pane_in_tile(
        tree: &egui_tiles::Tree<plexi_host_model::model::PaneId>,
        tile_id: egui_tiles::TileId,
    ) -> Option<plexi_host_model::model::PaneId> {
        match tree.tiles.get(tile_id)? {
            egui_tiles::Tile::Pane(id) => Some(*id),
            egui_tiles::Tile::Container(c) => c
                .children()
                .copied()
                .find_map(|child| Self::find_pane_in_tile(tree, child)),
        }
    }

    /// Route `DeliverNotifyAction` commands back to the originating view pane as
    /// `NotifyAction` events. Shared by the modal and the sidebar panel so both
    /// surfaces dispatch identically.
    pub(crate) fn dispatch_notify_action_cmds(
        &mut self,
        cmds: Vec<crate::app::view_trait::ViewCommand>,
    ) {
        use crate::app::view_trait::ViewCommand;
        for cmd in cmds {
            if let ViewCommand::DeliverNotifyAction {
                pane_id,
                notify_id,
                action_label,
                value,
                response_file,
                host_action,
            } = cmd
            {
                self.deliver_notify_action(
                    pane_id,
                    notify_id,
                    action_label,
                    value,
                    response_file,
                    host_action,
                );
            }
        }
    }

    pub(crate) fn record_context_visit(&mut self, context_id: u64) {
        self.context_visit_history.retain(|&id| id != context_id);
        self.context_visit_history.insert(0, context_id);
        self.context_visit_history.truncate(50);
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::HostHarness;
    use std::path::Path;

    /// Hot-reload `global` and `workspace` together, as a save of either does.
    fn reload(h: &mut HostHarness, root: &Path, global: &str, workspace: &str) {
        let workspace_path = crate::config::workspace_config_path(root);
        std::fs::create_dir_all(workspace_path.parent().unwrap()).unwrap();
        std::fs::write(crate::config::config_path(), global).unwrap();
        std::fs::write(workspace_path, workspace).unwrap();
        h.app.reload_config_for_workspace(Some(root));
    }

    fn config_errors(h: &HostHarness) -> Vec<&str> {
        h.app
            .pending_notifications
            .iter()
            .filter(|n| n.title == "Config Error")
            .map(|n| n.body.as_str())
            .collect()
    }

    #[test]
    fn reload_keeps_current_config_when_global_and_workspace_shortcuts_collide() {
        for (global, workspace, expected) in [
            (
                "[keybindings]\nquit = \"cmd+y\"\n",
                "font_size = 20.0\n[keybindings]\nopen_changelog = \"cmd+y\"\n",
                "'open_changelog' and 'quit' share the same key combo",
            ),
            (
                "[keys]\n\"cmd+y\" = \"run:gs\"\n",
                "font_size = 20.0\n[keybindings]\nopen_changelog = \"cmd+y\"\n",
                "[keys] `cmd+y` (\"run:gs\") conflicts with reserved shortcut `open_changelog`",
            ),
        ] {
            let mut h = HostHarness::new();
            h.app.notifications_enabled = true;
            let root = tempfile::tempdir().unwrap();
            reload(&mut h, root.path(), global, "font_size = 13.0\n");
            assert_eq!(h.app.config.font_size, Some(13.0));
            assert!(config_errors(&h).is_empty());

            reload(&mut h, root.path(), global, workspace);
            assert_eq!(h.app.config.font_size, Some(13.0), "current config is kept");
            assert_eq!(h.app.key_bindings.chord_for_id("open_changelog"), None);
            let errors = config_errors(&h);
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].matches(expected).count(), 1, "{errors:?}");

            // The host and `config check` reject the same pair of files.
            let (report, code) = crate::cli::config_cli::config_check_report(
                crate::cli::args::ConfigScope::Effective,
                Some(root.path()),
            )
            .unwrap();
            assert_eq!(code, 1, "{report}");
            assert!(report.contains(errors[0]), "{report}\n{errors:?}");

            reload(&mut h, root.path(), global, "font_size = 14.0\n");
            assert_eq!(h.app.config.font_size, Some(14.0), "fixing it reloads");
        }
    }

    #[test]
    fn reload_accepts_a_workspace_chord_the_global_config_freed() {
        let mut h = HostHarness::new();
        h.app.notifications_enabled = true;
        let root = tempfile::tempdir().unwrap();
        let quit_default = h.app.key_bindings.chord_for_id("quit");
        reload(
            &mut h,
            root.path(),
            "[keybindings]\nquit = \"cmd+alt+y\"\n",
            "font_size = 20.0\n[keybindings]\nopen_changelog = \"cmd+q\"\n",
        );
        assert!(config_errors(&h).is_empty(), "{:?}", config_errors(&h));
        assert_eq!(h.app.config.font_size, Some(20.0));
        assert_eq!(
            h.app.key_bindings.chord_for_id("open_changelog"),
            quit_default
        );
        assert_ne!(h.app.key_bindings.chord_for_id("quit"), quit_default);
    }
}
