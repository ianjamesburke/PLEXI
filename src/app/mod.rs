//! The Plexi window: its state, its frame loop, and the action dispatcher.

mod cli_actions;
pub(crate) mod debounce;
mod dispatch;
mod focus;
pub(crate) mod host_instance;
pub(crate) mod input_owner;
pub(crate) mod input_router;
pub(crate) mod pending_input;
pub(crate) mod quit;
pub(crate) mod quit_state;
pub(crate) mod render;
mod requests;
mod restore;
pub(crate) mod screenshot;
mod socket;
pub(crate) mod startup_error;
pub(crate) mod submit;
#[cfg(test)]
mod system_quit_tests;
mod terminal_events;
pub(crate) mod ui_mailbox;
pub(crate) mod ui_scale;
pub(crate) mod update_check;
pub mod zoom;

pub(crate) use focus::{CloseConfirmTarget, ContextCloseState, FocusKind};

use crate::config;
use crate::host::context::{Context, Window};
use crate::host::keys::{self, Action};
use crate::host::pane::Pane;
use crate::platform::logging::{mark_ui_phase, time_drain, UiPhase};
use crate::ui::theme::{self, Colors};
use crate::workspace::router::{ContextMove, WorkspaceRouter};
use egui_term::{PtyEvent, TerminalTheme};
use egui_tiles::{Tile, TileId, Tree};
use plexi_host_model::model::PaneId;
use plexi_protocol::HostRequest;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Instant;
use ui_mailbox::{MailboxReceiver, UiMailbox, UiWake};

/// What a `TextInputOverlay` commit should do.
#[derive(Clone, Debug)]
pub(crate) enum OverlayTarget {
    /// Set the root directory of the context with this stable ID.
    ContextRoot(u64),
}

/// Shared text-input overlay state. One instance per open modal.
#[derive(Clone, Debug)]
pub(crate) struct TextInputOverlay {
    pub label: String,
    pub hint: String,
    pub buffer: String,
    pub session: crate::ui::text_field::OpenSession,
}

struct PaneSwapAnim {
    from: egui::Rect,
    to: egui::Rect,
    started_at: Instant,
}

struct EdgePulse {
    tile: TileId,
    dir: keys::Direction,
    started_at: Instant,
}

pub(crate) struct ClickFlash {
    pub(crate) window_id: u64,
    pub(crate) tile: TileId,
    pub(crate) started_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContextRenameState {
    pub(crate) target_id: u64,
    pub(crate) origin_id: u64,
    pub(crate) buffer: String,
    pub(crate) session: crate::ui::text_field::OpenSession,
}

/// One `App::logic` pass's view of drag/resize input. See
/// `PlexiApp::detect_drag_active`.
#[derive(Clone, Copy)]
struct DragSignal {
    /// The window's size changed since the previous pass.
    window_resized: bool,
    /// A window resize or pointer drag is in progress, including its hold.
    active: bool,
}

pub struct PlexiApp {
    pub(crate) ctx: egui::Context,
    pub(crate) pty_event_rx: mpsc::Receiver<(u64, PtyEvent)>,
    pub(crate) pty_event_tx: mpsc::Sender<(u64, PtyEvent)>,
    pane_ipc_rx: MailboxReceiver<HostRequest>,
    pub(crate) ui_wake: Arc<dyn UiWake>,

    // Contexts, windows, panes.
    pub(crate) router: WorkspaceRouter,
    pub(crate) windows: Vec<Window>,
    pub(crate) active_window: usize,
    pub(crate) next_window_id: u64,
    pub(crate) host: plexi_host_model::model::HostModel,
    pub(crate) last_page_x_per_row: HashMap<u32, u32>,
    /// The window each context showed last, by context id.
    pub(crate) context_active_window: HashMap<u64, u64>,
    /// The pane each context focused last, by context id.
    pub(crate) context_last_pane: HashMap<u64, PaneId>,
    pub(crate) context_visit_history: Vec<u64>,

    // Saving the workspace.
    pub(crate) workspace_dirty: bool,
    pub(crate) last_workspace_save: Instant,
    pub(crate) workspace_save_retry_at: Option<Instant>,
    /// Set when the saved file could not be restored. This session then never
    /// saves over it.
    pub(crate) workspace_load_failure: Option<crate::workspace::WorkspaceLoadError>,

    // Configuration and looks.
    pub(crate) config: config::PlexiConfig,
    pub(crate) _config_watcher: Option<config::watcher::ConfigWatcher>,
    pub(crate) config_reload_rx: Option<MailboxReceiver<()>>,
    pub(crate) config_notice: Option<(String, Instant)>,
    pub(crate) last_config_error: Option<String>,
    pub(crate) key_bindings: keys::KeyBindings,
    pub(crate) binding_table: Vec<keys::BindingEntry>,
    pub(crate) theme: TerminalTheme,
    pub(crate) colors: Colors,
    pub(crate) default_font_size: f32,
    pub(crate) ui_scale: f32,
    pub(crate) ui_scale_persist_at: Option<Instant>,

    // Dialogs and other surfaces over the panes.
    pub(crate) focus_stack: crate::host::focus_stack::FocusStack<FocusKind>,
    pub(crate) sidebar_visible: bool,
    pub(crate) parked_section_expanded: bool,
    pub(crate) drag_context: Option<usize>,
    pub(crate) palette: Option<crate::overlays::palette::Palette>,
    pub(crate) show_shortcuts: bool,
    pub(crate) show_changelog: bool,
    pub(crate) renaming_pane: Option<PaneId>,
    pub(crate) rename_buffer: String,
    pub(crate) rename_session: crate::ui::text_field::OpenSession,
    pub(crate) context_rename: Option<ContextRenameState>,
    pub(crate) editing_description: Option<usize>,
    pub(crate) description_buffer: String,
    pub(crate) description_session: crate::ui::text_field::OpenSession,
    pub(crate) text_overlay: Option<(TextInputOverlay, OverlayTarget)>,
    pub(crate) text_overlay_browse_rx: Option<mpsc::Receiver<Option<PathBuf>>>,
    pub(crate) pane_close_dialog: Option<CloseConfirmTarget>,
    pub(crate) pending_context_close: Option<ContextCloseState>,

    // Focus history.
    pub(crate) focus_history_depth: usize,
    pub(crate) pane_focus_history: Vec<(u64, TileId)>,
    pub(crate) pane_focus_future: Vec<(u64, TileId)>,
    pub(crate) navigating_history: bool,
    pub(crate) last_logged_focus: Option<(u64, TileId)>,

    // Input.
    pub(crate) claimed_host_key_releases: HashSet<egui::Key>,
    pub(crate) terminal_traversal_lock: Option<PaneId>,
    /// This frame's keys came from the CLI, not from a person.
    pub(crate) synthetic_input_frame: bool,
    pub(crate) pending_host_keys: std::collections::VecDeque<pending_input::PendingHostKey>,

    // CLI requests that answer later.
    pending_submits: Vec<submit::PendingSubmit>,
    pub(crate) pending_screenshots: Vec<screenshot::PendingScreenshot>,

    // Quitting and updating.
    pub(crate) quit_coordinator: quit_state::QuitCoordinator,
    pub(crate) system_quit: crate::platform::system_quit::SystemQuitInbox,
    pub(crate) restart_scheduler: quit::RestartScheduler,
    pub(crate) display_version: String,
    pub(crate) update_rx: Option<MailboxReceiver<crate::host::update_status::UpdateEvent>>,
    pub(crate) update_check_launcher: update_check::UpdateCheckLauncher,
    pub(crate) update_status: crate::host::update_status::UpdateStatus,
    pub(crate) update_confirm_prompt: bool,
    last_update_check: Instant,

    // Frame bookkeeping.
    pub(crate) last_activity_tick: Instant,
    pub(crate) last_sent_window_title: Option<String>,
    pane_anims: Vec<PaneSwapAnim>,
    edge_pulse: Option<EdgePulse>,
    pub(crate) click_flash: Option<ClickFlash>,
    pub(crate) frame_tick: crate::platform::logging::FrameTick,
    pub(crate) ui_phase: crate::platform::logging::UiPhaseTracker,
    pub(crate) frame_diag_window: Option<(Instant, u32)>,
    pub(crate) prev_screen_rect: Option<egui::Rect>,
    pub(crate) drag_window_last_seen: Option<Instant>,
    pub(crate) resize_gesture: crate::platform::ui_profile::ResizeGesture,
    pub(crate) resize_clock: crate::platform::ui_profile::ResizeClock,
}

/// Fonts, accessibility and style, the same for the window and for tests.
fn configure_egui(ctx: &egui::Context, colors: &Colors) {
    theme::setup_fonts(ctx);
    ctx.enable_accesskit();
    ctx.set_visuals(egui::Visuals::dark());
    ctx.options_mut(|o| {
        o.zoom_with_keyboard = false;
        // Off the Mac egui closes the window on Ctrl+Q, which shells use.
        o.quit_shortcuts.clear();
    });
    theme::setup_style(ctx, colors);
}

impl PlexiApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        frame_tick: crate::platform::logging::FrameTick,
        heartbeat_ctx: crate::platform::logging::HeartbeatCtxSlot,
        ui_phase: crate::platform::logging::UiPhaseTracker,
    ) -> Self {
        // Hand the egui context to the heartbeat watchdog so it can tell
        // healthy zero-frame idle apart from a genuine UI freeze.
        if let Ok(mut slot) = heartbeat_ctx.lock() {
            *slot = Some(cc.egui_ctx.clone());
        }
        let ui_wake: Arc<dyn UiWake> = Arc::new(ui_mailbox::EguiWake::new(cc.egui_ctx.clone()));
        #[cfg(target_os = "macos")]
        {
            crate::platform::macos_menu::customize_app_menu();
            crate::platform::finder_service::register(Arc::clone(&ui_wake));
            // App Nap would hold back the wakes that deliver CLI requests.
            crate::platform::app_nap::disable_app_nap();
        }
        egui_term::set_repaint_diag_hook(|label| {
            use crate::platform::frame_diag::{note, RepaintCause};
            match label {
                "terminal_cursor_blink" => note(RepaintCause::TerminalCursorBlink),
                "terminal_search_blink" => note(RepaintCause::TerminalSearchBlink),
                "terminal_pty_output" => note(RepaintCause::TerminalPtyOutput),
                "pointer_tracking" => note(RepaintCause::PointerTracking),
                other => log::warn!(
                    target: "plexi::frame_diag",
                    "unknown egui_term repaint cause label: {other}"
                ),
            }
        });
        if crate::platform::ui_profile::enabled() {
            egui_term::set_span_hook(|label, nanos| {
                crate::platform::ui_profile::note_nanos(label, nanos)
            });
            log::info!(target: "plexi::ui_profile", "ui_profile: PLEXI_UI_PROFILE=1 is active");
        }

        let config = config::PlexiConfig::load();
        let profile_dir = config::config_dir();
        crate::host::process_cleanup::record_session_marker(&profile_dir);

        let (requests, pane_ipc_rx) = UiMailbox::channel(Arc::clone(&ui_wake), "pane_ipc");
        socket::spawn_listener(requests);

        let mut app = Self::base(
            cc.egui_ctx.clone(),
            frame_tick,
            ui_phase,
            config,
            Arc::clone(&ui_wake),
            pane_ipc_rx,
        );
        app.system_quit =
            crate::platform::system_quit::SystemQuitInbox::install(Arc::clone(&ui_wake));
        if let Some((watcher, rx)) =
            config::watcher::start(config::config_path(), Arc::clone(&ui_wake))
        {
            app._config_watcher = Some(watcher);
            app.config_reload_rx = Some(rx);
        }
        let dark_mode = app.colors.is_dark();
        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::SetTheme(if dark_mode {
                egui::SystemTheme::Dark
            } else {
                egui::SystemTheme::Light
            }));
        app.start_update_check(crate::host::update_status::CheckMode::Scheduled);
        if !app.restore_saved_workspace() {
            app.seed_first_pane();
        }
        app.reload_config();
        app
    }

    /// The app with one context and one empty window, and nothing running.
    fn base(
        ctx: egui::Context,
        frame_tick: crate::platform::logging::FrameTick,
        ui_phase: crate::platform::logging::UiPhaseTracker,
        config: config::PlexiConfig,
        ui_wake: Arc<dyn UiWake>,
        pane_ipc_rx: MailboxReceiver<HostRequest>,
    ) -> Self {
        let theme_cfg = theme::resolve_theme_config(&config);
        let colors = Colors::from_config(&theme_cfg);
        configure_egui(&ctx, &colors);
        let key_bindings = keys::build_key_bindings(config.keybindings.as_ref());
        let (pty_event_tx, pty_event_rx) = mpsc::channel();
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        // A Mac app started from Finder gets `/` as its directory.
        let start_dir = std::env::current_dir()
            .ok()
            .filter(|dir| dir != std::path::Path::new("/"))
            .unwrap_or_else(|| home.clone());
        let now = Instant::now();
        Self {
            ctx,
            pty_event_rx,
            pty_event_tx,
            pane_ipc_rx,
            system_quit: crate::platform::system_quit::SystemQuitInbox::detached(Arc::clone(
                &ui_wake,
            )),
            ui_wake,
            router: WorkspaceRouter::new(
                vec![Context {
                    name: "Default".into(),
                    root: home,
                    description: None,
                    context_id: 1,
                    parked: false,
                }],
                0,
            ),
            windows: vec![Window {
                name: String::new(),
                path: start_dir,
                tree: Tree::empty("plexi"),
                panes: Default::default(),
                focused_pane: None,
                zoomed_pane: None,
                grid_x: 0,
                grid_y: 0,
                window_id: 1,
                context_id: 1,
            }],
            active_window: 0,
            next_window_id: 2,
            host: plexi_host_model::model::HostModel::new(),
            last_page_x_per_row: HashMap::new(),
            context_active_window: HashMap::new(),
            context_last_pane: HashMap::new(),
            context_visit_history: Vec::new(),
            workspace_dirty: false,
            last_workspace_save: now,
            workspace_save_retry_at: None,
            workspace_load_failure: None,
            _config_watcher: None,
            config_reload_rx: None,
            config_notice: None,
            last_config_error: None,
            binding_table: keys::build_binding_table(&key_bindings),
            key_bindings,
            theme: theme::terminal_theme(&theme_cfg, config.terminal_minimum_contrast()),
            colors,
            default_font_size: config.font_size.unwrap_or(theme::FONT_SIZE),
            ui_scale: config
                .ui_scale
                .map_or(ui_scale::UI_SCALE_DEFAULT, ui_scale::clamp_scale),
            ui_scale_persist_at: None,
            focus_stack: Default::default(),
            sidebar_visible: true,
            parked_section_expanded: false,
            drag_context: None,
            palette: None,
            show_shortcuts: false,
            show_changelog: false,
            renaming_pane: None,
            rename_buffer: String::new(),
            rename_session: crate::ui::text_field::OpenSession::new(),
            context_rename: None,
            editing_description: None,
            description_buffer: String::new(),
            description_session: crate::ui::text_field::OpenSession::new(),
            text_overlay: None,
            text_overlay_browse_rx: None,
            pane_close_dialog: None,
            pending_context_close: None,
            focus_history_depth: config.focus_history_depth.unwrap_or(100),
            pane_focus_history: Vec::new(),
            pane_focus_future: Vec::new(),
            navigating_history: false,
            last_logged_focus: None,
            claimed_host_key_releases: HashSet::new(),
            terminal_traversal_lock: None,
            synthetic_input_frame: false,
            pending_host_keys: Default::default(),
            pending_submits: Vec::new(),
            pending_screenshots: Vec::new(),
            quit_coordinator: Default::default(),
            #[cfg(not(test))]
            restart_scheduler: quit::schedule_installed_restart,
            #[cfg(test)]
            restart_scheduler: quit::test_restart_scheduler::record,
            display_version: crate::distribution::version_text().to_string(),
            update_rx: None,
            #[cfg(not(test))]
            update_check_launcher: crate::cli::updater::spawn_update_check,
            #[cfg(test)]
            update_check_launcher: update_check::test_launcher::record,
            update_status: Default::default(),
            update_confirm_prompt: false,
            last_update_check: now,
            last_activity_tick: now,
            last_sent_window_title: None,
            pane_anims: Vec::new(),
            edge_pulse: None,
            click_flash: None,
            frame_tick,
            ui_phase,
            frame_diag_window: None,
            prev_screen_rect: None,
            drag_window_last_seen: None,
            resize_gesture: Default::default(),
            resize_clock: Default::default(),
            config,
        }
    }

    /// Start one terminal in the empty first window.
    fn seed_first_pane(&mut self) {
        let context = self.pane_context_env_for_window(0);
        let cwd = self.windows[0].path.clone();
        let launch = self.terminal_launch(context, Some(cwd), None);
        if self.seed_window_root_pane(0, launch).is_none() {
            log::warn!("first boot: the first terminal did not start; showing the empty window");
        }
    }

    /// The app for headless tests: nothing is restored, no update check runs
    /// and no socket listens. The sender stands in for the socket.
    #[cfg(test)]
    pub fn new_for_test(
        ctx: egui::Context,
        frame_tick: crate::platform::logging::FrameTick,
    ) -> (Self, UiMailbox<HostRequest>) {
        Self::new_for_test_with_config(ctx, frame_tick, config::PlexiConfig::default())
    }

    #[cfg(test)]
    pub fn new_for_test_with_config(
        ctx: egui::Context,
        frame_tick: crate::platform::logging::FrameTick,
        config: config::PlexiConfig,
    ) -> (Self, UiMailbox<HostRequest>) {
        let ui_wake: Arc<dyn UiWake> = Arc::new(ui_mailbox::EguiWake::new(ctx.clone()));
        let (requests, pane_ipc_rx) = UiMailbox::channel(Arc::clone(&ui_wake), "pane_ipc");
        let app = Self::base(
            ctx,
            frame_tick,
            Default::default(),
            config,
            ui_wake,
            pane_ipc_rx,
        );
        (app, requests)
    }

    /// Put a running terminal in window 0 without choosing its place. Returns
    /// its tile and pane ids.
    #[cfg(test)]
    pub(crate) fn add_test_pane(&mut self) -> (TileId, PaneId) {
        let context = self.pane_context_env_for_window(0);
        let launch = self.terminal_launch(context, Some(std::env::temp_dir()), None);
        let pane = self.construct_terminal(launch).expect("test terminal starts");
        let pane_id = pane.id;
        self.windows[0].panes.insert(pane_id, pane).unwrap();
        let tile_id = self.windows[0].tree.tiles.insert_pane(pane_id);
        if self.windows[0].tree.root().is_none() {
            self.windows[0].tree.root = Some(tile_id);
        }
        (tile_id, pane_id)
    }

    /// Lay the context's first page out as `columns`, each a stack of panes.
    #[cfg(test)]
    pub(crate) fn set_context_columns(&mut self, context_id: u64, columns: Vec<Vec<PaneId>>) {
        let window = self
            .windows
            .iter_mut()
            .find(|window| window.context_id == context_id)
            .expect("the context has a page");
        let columns = columns
            .into_iter()
            .map(|panes| {
                let tiles: Vec<_> = panes
                    .iter()
                    .map(|pane| window.tree.tiles.find_pane(pane).expect("a pane of the page"))
                    .collect();
                match tiles[..] {
                    [only] => only,
                    _ => window.tree.tiles.insert_vertical_tile(tiles),
                }
            })
            .collect();
        window.tree.root = Some(window.tree.tiles.insert_horizontal_tile(columns));
        window.simplify_and_reconcile();
        if window.focused_pane.is_none() {
            window.focused_pane = window.tree.root.and_then(|root| window.find_first_pane_in(root));
        }
    }

    /// Put a running terminal in a window and focus it.
    #[cfg(test)]
    pub(crate) fn add_focused_test_pane(&mut self, win_idx: usize) -> PaneId {
        let context = self.pane_context_env_for_window(win_idx);
        let launch = self.terminal_launch(context, Some(std::env::temp_dir()), None);
        let pane = self.construct_terminal(launch).expect("test terminal starts");
        let pane_id = pane.id;
        let window = &mut self.windows[win_idx];
        window.panes.insert(pane_id, pane).unwrap();
        let tile = window.tree.tiles.insert_pane(pane_id);
        window.tree.root.get_or_insert(tile);
        window.focused_pane = Some(tile);
        pane_id
    }

    /// Search every window for a pane. Returns (window index, tile id).
    pub(crate) fn find_pane_in_any_window(&self, pane_id: PaneId) -> Option<(usize, TileId)> {
        self.windows
            .iter()
            .enumerate()
            .find_map(|(idx, win)| win.tree.tiles.find_pane(&pane_id).map(|tile| (idx, tile)))
    }

    /// The pane that has focus in the active window.
    pub(crate) fn active_focused_pane_id(&self) -> Option<PaneId> {
        let window = self.windows.get(self.active_window)?;
        let tile = window.find_first_pane_in(window.focused_pane?)?;
        match window.tree.tiles.get(tile)? {
            Tile::Pane(pane_id) => Some(*pane_id),
            Tile::Container(_) => None,
        }
    }

    /// Focus a tile in a window, and flash it.
    pub(crate) fn set_window_focused_pane(&mut self, win_idx: usize, tile: TileId) {
        self.windows[win_idx].navigate_to(tile);
        self.click_flash = Some(ClickFlash {
            window_id: self.windows[win_idx].window_id,
            tile,
            started_at: Instant::now(),
        });
    }

    /// Put a window's focus back where it was.
    pub(crate) fn restore_window_focused_pane(&mut self, win_idx: usize, saved: Option<TileId>) {
        self.windows[win_idx].focused_pane = saved;
    }

    pub(crate) fn open_rename_for_focused(&mut self) {
        let Some(pane_id) = self.active_focused_pane_id() else {
            return;
        };
        self.rename_buffer = self
            .pane(pane_id)
            .and_then(|pane| pane.name.clone())
            .unwrap_or_default();
        self.renaming_pane = Some(pane_id);
        self.rename_session = crate::ui::text_field::OpenSession::new();
        // At once, so the rest of this frame already sees the dialog.
        self.sync_dialog_focus();
        log::info!("rename_pane: opened for pane {pane_id}");
    }

    /// Open the context description dialog for the context at `ctx_idx`.
    pub(crate) fn open_description_edit(&mut self, ctx_idx: usize) {
        log::info!("sidebar: edit context description ctx_idx={ctx_idx}");
        self.editing_description = Some(ctx_idx);
        self.description_buffer = self
            .router
            .get(ctx_idx)
            .description
            .clone()
            .unwrap_or_default();
        self.description_session = crate::ui::text_field::OpenSession::new();
        self.sync_dialog_focus();
    }

    /// Single entry point for opening a context rename. Used by Cmd+Shift+R
    /// (active context) and by Cmd+R falling through from a focused portal
    /// pane (the portal's target subcontext). The centered overlay owns input.
    pub(crate) fn open_context_rename(&mut self, ctx_idx: usize) {
        self.cancel_context_rename("replaced");
        let target = self.router.get(ctx_idx);
        self.context_rename = Some(ContextRenameState {
            target_id: target.context_id,
            origin_id: self.router.active().context_id,
            buffer: target.name.to_string(),
            session: crate::ui::text_field::OpenSession::new(),
        });
        log::info!("context_rename: opened context_id={}", target.context_id);
        self.sync_dialog_focus();
    }

    pub(crate) fn cancel_context_rename(&mut self, reason: &str) {
        if let Some(edit) = self.context_rename.take() {
            log::info!(
                "context_rename: cancelled context_id={} reason={reason}",
                edit.target_id
            );
            self.sync_dialog_focus();
        }
    }

    pub(crate) fn commit_context_rename(&mut self) {
        self.sync_dialog_focus();
        if let Some(edit) = self.context_rename.take() {
            if let Some(idx) = self.router.position(|c| c.context_id == edit.target_id) {
                self.rename_context(idx, &edit.buffer);
                log::info!("context_rename: committed context_id={}", edit.target_id);
            }
            self.sync_dialog_focus();
        }
    }
    pub(crate) fn context_name_for(&self, context_id: u64) -> String {
        self.router
            .iter()
            .find(|c| c.context_id == context_id)
            .map(|c| c.name.to_string())
            .unwrap_or_default()
    }

    pub(crate) fn context_description_for(&self, context_id: u64) -> String {
        self.router
            .iter()
            .find(|c| c.context_id == context_id)
            .and_then(|c| c.description.clone())
            .unwrap_or_default()
    }

    pub(crate) fn context_root_for(&self, context_id: u64) -> Option<PathBuf> {
        self.router
            .iter()
            .find(|c| c.context_id == context_id)
            .map(|c| c.root.clone())
    }
}

impl eframe::App for PlexiApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if raw_input.viewport().close_requested() {
            quit::trace("close_input_delivered");
        }
        if self.quit_coordinator.blocks_input() {
            return;
        }
        self.synthetic_input_frame = false;
        self.fulfill_screenshot_events(ctx, raw_input);
        // A hidden window runs `ui` only while a host key is queued; on its
        // other passes the queue waits rather than being eaten.
        if raw_input.viewport().visible() == Some(false) && !self.wants_hidden_ui_pass() {
            return;
        }
        if self.deliver_next_host_key(raw_input) {
            self.synthetic_input_frame = true;
            ctx.request_repaint();
        }
    }

    /// A host key waits for a widget pass; a hidden window gets one
    /// (unpainted) while any is queued, so the CLI can drive a covered host.
    fn wants_hidden_ui_pass(&self) -> bool {
        !self.pending_host_keys.is_empty()
    }

    /// Everything that does not draw. eframe skips `ui` while the window is
    /// minimized or covered but still runs `logic` for each repaint request,
    /// so whatever serves the CLI or the terminals belongs here.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.service_system_quit();
        if self.service_quit(frame) {
            return;
        }
        mark_ui_phase(&self.ui_phase, UiPhase::Logic);
        let logic_start = Instant::now();
        let drag = self.detect_drag_active(ctx);
        self.resize_gesture
            .begin_pass(logic_start, drag.window_resized, frame.info().cpu_usage);
        crate::platform::ui_profile::set_drag_active(drag.active);
        self.update_preamble(drag.active);
        if self.service_quit(frame) {
            return;
        }
        self.release_unowned_terminal_holds(ctx);
        let resize_now = self.resize_clock.now();
        self.settle_terminal_resizes(ctx, resize_now);
        self.apply_ui_scale(ctx);
        crate::platform::titlebar::update_metrics(ctx, frame);
        self.flush_ui_scale_persist();

        #[cfg(target_os = "macos")]
        {
            crate::platform::macos_menu::apply_version_title_once();
            if crate::platform::macos_menu::take_reload_config_flag() {
                self.reload_config();
            }
            if crate::platform::macos_menu::take_open_config_flag() {
                self.edit_config_file(crate::config::ensure_config_file());
            }
        }
        let config_changed = self
            .config_reload_rx
            .as_ref()
            .is_some_and(|rx| std::iter::from_fn(|| rx.try_recv().ok()).count() > 0);
        if config_changed {
            self.reload_config();
        }
        // A second host that took this profile's socket leaves this window
        // unreachable from the CLI: say so once.
        if let Some(message) = quit::check_notify_socket_ownership() {
            self.config_notice = Some((
                format!("Plexi lost its command socket. {message}"),
                Instant::now(),
            ));
        }

        mark_ui_phase(&self.ui_phase, UiPhase::Screenshots);
        time_drain("service_pending_screenshots", || {
            self.service_pending_screenshots(ctx, frame.wgpu_render_state())
        });
        self.service_pending_input(ctx);
        mark_ui_phase(&self.ui_phase, UiPhase::Submits);
        self.service_submits(ctx);

        self.resolve_auto_context_names();
        let logic_elapsed = logic_start.elapsed();
        self.resize_gesture.note_app_time(logic_elapsed);
        crate::platform::ui_profile::note_nanos("logic_total", logic_elapsed.as_nanos() as u64);
        mark_ui_phase(&self.ui_phase, UiPhase::LogicComplete);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.quit_coordinator.blocks_input() {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            return;
        }
        let ctx = &ui.ctx().clone();
        // Before any dialog takes the frame's input.
        input_owner::note_tab_key(ctx);
        self.note_pointer_press_owner(ctx);
        let ui_start = Instant::now();
        mark_ui_phase(&self.ui_phase, UiPhase::UiRender);
        self.frame_tick
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.note_frame_diagnostics(ctx);

        // The top dialog reads the keys first. Cmd+W belongs to it too, as
        // Escape: never to the pane beneath it.
        if self.focus_stack.top().is_some() {
            self.close_chord_cancels_dialog(ctx);
            self.run_modal_phase(ctx);
        }

        let mut input = input_router::PlexiInput::take_from(ctx);
        // Cancel the quit toast before the terminal can claim Escape.
        if self.quit_coordinator.keyboard_presses() > 0
            && self.confirm_quit()
            && input.consume_key_exact(egui::Modifiers::NONE, egui::Key::Escape)
        {
            self.reset_keyboard_quit_confirmation();
            quit::trace("keyboard_confirmation_cancelled");
        }
        // Escape closes an open menu before the terminal sees it.
        if egui::Popup::is_any_open(ctx)
            && input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
        {
            egui::Popup::close_all(ctx);
        }
        let captured = self.input_captured_by_overlay();
        // Bound chords leave the input here, so a shell never sees them.
        let actions = keys::poll_actions(
            &mut input,
            &self.binding_table,
            &mut self.claimed_host_key_releases,
            captured,
        );
        self.update_window_title(ctx);

        let delivered = (!actions.is_empty()).then(|| input.clone());
        input.give_back(ctx);
        let top_before = self.focus_stack.top();
        let mut opened_at = None;
        for (position, action) in actions {
            let top = self.focus_stack.top();
            self.dispatch_host_action(action, ctx);
            if self.focus_stack.top() != top {
                opened_at = Some(position);
            }
        }
        // A dialog opened by a chord in this pass runs now, so text typed
        // after the chord in the same delivery reaches its field. What came
        // before the chord was typed to the old owner and is held out.
        if self.focus_stack.top().is_some() && self.focus_stack.top() != top_before {
            let before_opening = delivered
                .zip(opened_at)
                .map(|(delivered, at)| delivered.events_before(at))
                .unwrap_or_default();
            let held = input_router::PlexiInput::hold_out(ctx, before_opening);
            self.run_modal_phase(ctx);
            held.give_back(ctx);
        }

        if self.quit_coordinator.blocks_input() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            return;
        }
        // macOS can deliver both Cmd+Q and a close event in one pass. Always
        // cancel eframe's close; the coordinator owns saving, hiding and exit.
        if ctx.input(|i| i.viewport().close_requested()) {
            mark_ui_phase(&self.ui_phase, UiPhase::CloseRequest);
            quit::trace("close_request");
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.quit_coordinator.is_active()
                || !self.confirm_quit()
                || self.quit_coordinator.keyboard_presses() == 0
            {
                self.ask_then_quit(quit::ExitReason::WindowClosed);
            }
        }
        if self.quit_coordinator.blocks_input() {
            return;
        }

        // Take the keys before the panes draw, or egui's own widgets would
        // swallow some (Cmd+A selects all) before the terminal reads them.
        let focused_terminal_input = self.take_focused_terminal_input(ctx);
        input_owner::publish_frame_input_owner(ctx, self.host_input_owner());
        input_owner::publish_pointer_admission(ctx, self.focus_stack.press_owner().is_none());
        self.render_panels(ui, focused_terminal_input);
        if !ctx.input(|i| i.pointer.any_down()) {
            self.focus_stack.release_presses();
        }
        self.log_focus_change();

        // Last: make egui's widget focus follow the input owner. Nothing
        // after this may change either.
        self.reconcile_egui_focus(ctx);
        let ui_elapsed = ui_start.elapsed();
        self.resize_gesture.note_app_time(ui_elapsed);
        self.resize_gesture.note_paint();
        crate::platform::ui_profile::end_frame(ui_elapsed);
        mark_ui_phase(&self.ui_phase, UiPhase::RendererPresent);
    }

    fn on_exit(&mut self) {
        mark_ui_phase(&self.ui_phase, UiPhase::Exit);
        quit::trace("on_exit_begin");
        // Last resort: the backend can tear the window down first. A normal
        // quit hides, saves and exits from `logic` and never gets here. No
        // dialog can answer, so a failing save is retried a few times.
        log::info!("quit_phase: on_exit begin; backend teardown takes the quit");
        self.exit_from_teardown(std::time::Duration::from_secs(1));
    }
}

impl PlexiApp {
    /// Count this frame and what caused it; log a summary every 10 seconds.
    fn note_frame_diagnostics(&mut self, ctx: &egui::Context) {
        use crate::platform::frame_diag;
        let (started, frames) = self
            .frame_diag_window
            .get_or_insert_with(|| (Instant::now(), 0));
        *frames += 1;
        let (frames, elapsed) = (*frames, started.elapsed());
        if ctx.input(|i| !i.raw.events.is_empty()) {
            frame_diag::note(frame_diag::RepaintCause::UserInput);
        }
        frame_diag::note_egui_causes(&ctx.repaint_causes());
        if elapsed >= std::time::Duration::from_secs(10) {
            let counts = frame_diag::snapshot_and_reset();
            log::debug!(
                target: "plexi::frame_diag",
                "{}",
                frame_diag::summary_line(frames, elapsed.as_secs_f32(), &counts)
            );
            let egui_counts = frame_diag::egui_snapshot_and_reset();
            log::debug!(
                target: "plexi::frame_diag",
                "{}",
                frame_diag::egui_summary_line(&egui_counts, 8)
            );
            self.frame_diag_window = Some((Instant::now(), 0));
        }
    }

    fn close_chord_cancels_dialog(&mut self, ctx: &egui::Context) {
        let (close_modifiers, close_key) = self.key_bindings.close_pane;
        let mut claimed = false;
        ctx.input_mut(|input| {
            for event in &mut input.events {
                if let egui::Event::Key {
                    key,
                    modifiers,
                    physical_key,
                    ..
                } = event
                {
                    if *key == close_key && modifiers.matches_logically(close_modifiers) {
                        claimed = true;
                        *key = egui::Key::Escape;
                        *physical_key = None;
                        *modifiers = egui::Modifiers::NONE;
                    }
                }
            }
        });
        if claimed {
            self.claimed_host_key_releases.insert(close_key);
        }
    }

    /// The top dialog's part of a pass: its keys, then its drawing.
    fn run_modal_phase(&mut self, ctx: &egui::Context) {
        let Some(handler) = self.focus_stack.top() else {
            return;
        };
        let mut input = input_router::PlexiInput::take_from(ctx);
        self.handle_dialog_key(handler, &mut input);
        // What it did not claim goes back, for the text field it draws.
        input.give_back(ctx);
        // Its key handler may have closed it or opened another.
        if let Some(kind) = self.focus_stack.top() {
            // The dialog's field takes focus as it registers, so the owner
            // must be this frame's, not the last one's.
            input_owner::publish_frame_input_owner(ctx, self.host_input_owner());
            self.draw_dialog(kind, ctx);
            if !ctx.will_discard() {
                self.focus_stack.note_drawn(kind, ctx.cumulative_pass_nr());
            }
        }
        self.sync_dialog_focus();
        // Text in the delivery that closed a dialog was typed into it. The
        // terminal behind it takes focus at once and must not read it again.
        if !self.focus_stack.contains(&handler) {
            ctx.input_mut(|i| {
                i.events
                    .retain(|e| !matches!(e, egui::Event::Text(_) | egui::Event::Paste(_)))
            });
        }
    }

    /// Name the OS window after the active context and pane.
    fn update_window_title(&mut self, ctx: &egui::Context) {
        let window = &self.windows[self.active_window];
        let context = self.router.active();
        let in_context = |w: &&Window| w.context_id == context.context_id;
        let context_label = if self.windows.iter().filter(in_context).count() > 1 {
            format!("{} ({},{})", context.name, window.grid_x, window.grid_y)
        } else {
            context.name.to_string()
        };
        let pane_name = self
            .active_focused_pane_id()
            .and_then(|id| window.panes.get(&id))
            .and_then(|pane| pane.name.clone());
        let title = match pane_name {
            Some(name) => format!("{context_label} — {name}"),
            None => context_label,
        };
        // Only on change: every viewport command asks for another frame.
        if self.last_sent_window_title.as_deref() != Some(title.as_str()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_sent_window_title = Some(title);
        }
    }

    /// Run an action, whether a key or the palette chose it.
    pub(crate) fn dispatch_host_action(&mut self, action: Action, ctx: &egui::Context) {
        log::info!("command: dispatch id={}", action.command_id());
        // No wildcard arm: a new `Action` must not compile until it is
        // handled here.
        match action {
            Action::SplitRight => {
                self.split_focused(true);
            }
            Action::SplitDown => {
                self.split_focused(false);
            }
            Action::Navigate(dir) => {
                let source = self.active_window;
                let old_focus = self.windows[source].focused_pane;
                let old_window_id = self.windows[source].window_id;
                if self.navigate_columns_strip(dir) {
                    self.windows[source].clear_zoom();
                    self.windows[self.active_window].clear_zoom();
                }
                let window = &self.windows[self.active_window];
                if window.window_id != old_window_id || window.focused_pane != old_focus {
                    self.push_focus_history(old_window_id, old_focus);
                }
            }
            Action::SwapPane(dir) => self.swap_pane_action(dir),
            Action::SendPane(dir) => self.send_pane_action(dir),
            Action::ClosePane => {
                let target = self
                    .confirm_close()
                    .then(|| self.close_confirm_target_for_focused())
                    .flatten();
                match target {
                    Some(target) => self.ask_to_close_pane(target),
                    None => {
                        self.execute_close_pane();
                        self.mark_workspace_dirty();
                    }
                }
            }
            Action::FocusHistoryBack => self.step_focus_history_back(),
            Action::FocusHistoryForward => self.step_focus_history_forward(),
            Action::NewTab => {
                let win_idx = self.active_window;
                let anchor = self.focused_tab_anchor(win_idx);
                let context = self.pane_context_env_for_window(win_idx);
                let cwd = self.tab_cwd(win_idx, anchor);
                let launch = self.terminal_launch(context, Some(cwd), None);
                if let Err(error) = self.new_tab(win_idx, anchor, launch) {
                    log::warn!("new_tab: {error}");
                }
                self.mark_workspace_dirty();
            }
            Action::ToggleZoom => self.toggle_pane_zoom(),
            Action::Quit => self.request_keyboard_quit(ctx),
            Action::ToggleSidebar => self.sidebar_visible = !self.sidebar_visible,
            Action::ToggleShortcuts => {
                self.show_shortcuts = !self.show_shortcuts;
                self.sync_dialog_focus();
            }
            Action::ToggleCommandPalette => {
                if self.palette.is_some() {
                    self.close_palette();
                } else {
                    self.open_palette("");
                }
            }
            Action::RenamePane => self.open_rename_for_focused(),
            Action::SwitchContext(n) => {
                // The position in the sidebar, which leaves parked ones out.
                if let Some(&idx) = self.router.unparked().get(n) {
                    self.switch_workspace(idx);
                }
            }
            Action::NextTab => self.cycle_tab(true),
            Action::PrevTab => self.cycle_tab(false),
            Action::NextContext | Action::PrevContext => {
                if let Some(idx) = self.router.cycle(action == Action::NextContext) {
                    self.switch_workspace(idx);
                }
            }
            Action::MoveContextUp | Action::MoveContextDown => {
                let to = if action == Action::MoveContextUp {
                    ContextMove::Up
                } else {
                    ContextMove::Down
                };
                if self.router.reorder(self.router.active_idx(), to) {
                    self.mark_workspace_dirty();
                }
            }
            Action::IncreasePaneFontSize => self.change_pane_font_size(Some(1.0)),
            Action::DecreasePaneFontSize => self.change_pane_font_size(Some(-1.0)),
            Action::ResetPaneFontSize => self.change_pane_font_size(None),
            Action::UiScaleUp => self.set_ui_scale(ui_scale::step_up(self.ui_scale)),
            Action::UiScaleDown => self.set_ui_scale(ui_scale::step_down(self.ui_scale)),
            Action::UiScaleReset => self.set_ui_scale(ui_scale::reset()),
            Action::ScrollUp => self.scroll_focused_pane(3),
            Action::ScrollDown => self.scroll_focused_pane(-3),
            Action::OpenConfig => {
                self.edit_config_file(crate::config::ensure_config_file());
            },
            Action::ReloadConfig => self.reload_config(),
            Action::RenameContext => self.open_context_rename(self.router.active_idx()),
            Action::NewPageRight => {
                if self.windows[self.active_window].panes.is_empty() {
                    self.reset_active_context();
                } else {
                    self.new_page_right();
                }
                self.mark_workspace_dirty();
            }
            Action::NewContext => {
                self.new_context();
                self.mark_workspace_dirty();
            }
            Action::SetContextRootFromCwd => {
                let cwd = self
                    .active_focused_pane_id()
                    .and_then(|id| self.pane(id))
                    .and_then(Pane::cwd);
                match cwd {
                    Some(cwd) => {
                        let context_id = self.router.active().context_id;
                        if let Err(error) = self.commit_context_root(context_id, &cwd) {
                            log::warn!("set_context_root: {error}");
                        }
                    }
                    None => log::info!("set_context_root: the focused pane has no directory"),
                }
            }
            Action::ParkContext => self.toggle_park_active_context(),
            Action::CloseContext => {
                if let Err(error) = self.close_context_action(self.router.active().context_id) {
                    log::info!("close_context: {error}");
                }
            }
            Action::SetupCli => match crate::cli::setup::setup_external_shell(true) {
                Ok(report) => self.notice(&format!(
                    "Installed {} at {}.",
                    report.cli_name,
                    report.shim_path.display()
                )),
                Err(error) => self.notice(&format!("Could not install the plexi command: {error}")),
            },
            Action::CheckForUpdates => {
                self.start_update_check(crate::host::update_status::CheckMode::Manual);
                if !self.show_changelog {
                    self.toggle_changelog();
                }
            }
            Action::RestartToUpdate => {
                if self.update_status.ready().is_some() {
                    self.offer_update_restart("palette");
                } else {
                    self.notice("No update is ready to install.");
                }
            }
        }
    }

    /// Show one line at the bottom of the window for a few seconds.
    pub(crate) fn notice(&mut self, message: &str) {
        log::info!("notice: {message}");
        self.config_notice = Some((message.to_string(), Instant::now()));
        self.ctx.request_repaint();
    }

    /// Open a config file in the system's text editor.
    pub(crate) fn edit_config_file(&mut self, path: PathBuf) {
        if let Err(error) = crate::platform::process::open_in_text_editor(&path) {
            self.notice(&format!("Could not open {}: {error}", path.display()));
        }
    }

    /// Change the focused terminal's text size by `delta`, or reset it.
    fn change_pane_font_size(&mut self, delta: Option<f32>) {
        let default = self.default_font_size;
        let Some(pane) = self
            .active_focused_pane_id()
            .and_then(|id| self.pane_mut(id))
        else {
            return;
        };
        pane.font_size = delta
            .map_or(default, |delta| pane.font_size + delta)
            .clamp(8.0, 32.0);
    }

    /// The one place a terminal's desired size reaches its PTY. Runs on every
    /// logic pass, visible or not, so a terminal that stopped being painted
    /// still converges. Commits everything settled; of those due only by max
    /// hold, the one waiting longest, so a long drag reflows one per pass.
    fn settle_terminal_resizes(&mut self, ctx: &egui::Context, now: std::time::Instant) {
        use egui_term::HeldResize;
        let mut commits = 0;
        let mut soonest: Option<std::time::Duration> = None;
        let mut oldest: Option<(std::time::Instant, &mut Pane)> = None;
        let clock = self.resize_clock;
        let live = self.windows.iter_mut().flat_map(|win| win.panes.values_mut());
        for terminal in live {
            match terminal.backend.held_resize(now) {
                None => {}
                Some(HeldResize::Settled) => {
                    commits += u32::from(terminal.backend.commit_held_resize(|| clock.now()));
                }
                Some(HeldResize::Waiting(delay)) => {
                    soonest = Some(soonest.map_or(delay, |s| s.min(delay)));
                }
                Some(HeldResize::OverHeld { held_since }) => {
                    // Whichever loses waits for the next pass.
                    if oldest.is_some() {
                        soonest = Some(std::time::Duration::ZERO);
                    }
                    if oldest.as_ref().is_none_or(|(since, _)| held_since < *since) {
                        oldest = Some((held_since, terminal));
                    }
                }
            }
        }
        if let Some((_, terminal)) = oldest {
            commits += u32::from(terminal.backend.commit_held_resize(|| clock.now()));
        }
        self.resize_gesture.note_pty_commits(commits);
        if let Some(delay) = soonest {
            let predicted = ctx.input(|i| i.predicted_dt);
            ctx.request_repaint_after(egui_term::resize_wake_delay(delay, predicted));
        }
    }

    /// Read once per `App::logic` pass. A drag/resize gesture is active while
    /// the pointer is down and moving, the content rect changed since the
    /// last pass (window resize), or either fired within the last 300ms
    /// (stint 0731). The trailing hold keeps the gesture from flapping
    /// between frames when it pauses briefly; the scheduled repaint makes
    /// sure a pass runs after the hold, so the gesture ends (and a deferred
    /// workspace save lands) even if no other input arrives (stint 1224).
    fn detect_drag_active(&mut self, ctx: &egui::Context) -> DragSignal {
        // Physical pixels, so a UI-scale change is not a window resize.
        let screen_rect = ctx.content_rect() * ctx.pixels_per_point();
        let window_resized = self
            .prev_screen_rect
            .replace(screen_rect)
            .is_some_and(|previous| previous != screen_rect);
        let pointer_dragging = ctx.input(|i| i.pointer.any_down() && i.pointer.is_moving());

        let now = self.resize_clock.now();
        let hold = crate::platform::ui_profile::RESIZE_GESTURE_HOLD;
        if window_resized || pointer_dragging {
            self.drag_window_last_seen = Some(now);
        }
        let remaining = self
            .drag_window_last_seen
            .and_then(|last_seen| hold.checked_sub(now.duration_since(last_seen)))
            .filter(|remaining| !remaining.is_zero());
        if let Some(remaining) = remaining {
            // Re-armed on every pass inside the hold, not only on passes that
            // moved: a sooner repaint (a deferring terminal's settle pass)
            // supersedes the earlier request, and that pass must schedule the post-hold
            // pass itself or an idle host never ends the gesture.
            let predicted = ctx.input(|i| i.predicted_dt);
            ctx.request_repaint_after(remaining + std::time::Duration::from_secs_f32(predicted));
        }
        DragSignal {
            window_resized,
            active: remaining.is_some(),
        }
    }

}


/// Split a key string into its modifier names and base key. A trailing `+`
/// is the plus key itself (`"+"`, `"alt++"`), matching
/// `key_str_to_egui_raw_input`.
fn split_key_chord(key: &str) -> (Vec<&str>, &str) {
    if key == "+" {
        (Vec::new(), "+")
    } else if let Some(prefix) = key.strip_suffix("++") {
        (prefix.split('+').collect(), "+")
    } else {
        let mut parts: Vec<&str> = key.split('+').collect();
        let base = parts.pop().unwrap_or(key);
        (parts, base)
    }
}

fn terminal_key_error(key: &str, reason: &str) -> String {
    format!(
        "unsupported terminal key {key:?}: {reason}; nothing was sent. Terminal panes \
         accept one character, enter, escape, space, tab, backspace, up, down, left, \
         right, plus, minus, equals, ctrl+<a-z @ [ \\ ] ^ _ - space>, shift+tab, and \
         alt+<any of those except arrows and shift+tab> (see `plexi pane key --help`)"
    )
}

/// The C0 byte a terminal sends for Ctrl plus `base`, for the keys with a
/// defined control code (the same set `egui_term`'s physical Ctrl bindings
/// emit). `None` for anything else, which the caller rejects.
fn ctrl_key_byte(base_lower: &str, single: Option<char>) -> Option<u8> {
    if base_lower == "space" {
        return Some(0x00);
    }
    if base_lower == "minus" {
        return Some(0x1f);
    }
    match single?.to_ascii_lowercase() {
        c @ ('a'..='z' | '@' | '[' | '\\' | ']' | '^' | '_') => Some((c as u8) & 0x1f),
        '-' => Some(0x1f),
        _ => None,
    }
}

/// Translate a `plexi pane key` string into the bytes a terminal pane's PTY
/// receives, or explain why it cannot be sent.
///
/// Names and modifiers are case-insensitive; a single character keeps its
/// case. Alt uses the legacy meta encoding (ESC, then the key's byte), which
/// is what `egui_term`'s physical Alt bindings write; it applies only to keys
/// that encode as one character, because cursor keys carry modifiers as CSI
/// parameters instead. Anything outside the vocabulary is an error, so a key
/// description is never typed into the terminal as text.
fn key_str_to_pty_bytes(key: &str) -> Result<Vec<u8>, String> {
    let (modifier_names, base) = split_key_chord(key);
    let (mut ctrl, mut alt, mut shift) = (false, false, false);
    for name in &modifier_names {
        let flag = match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => &mut ctrl,
            "alt" | "option" => &mut alt,
            "shift" => &mut shift,
            "cmd" | "command" | "meta" | "super" => {
                return Err(terminal_key_error(
                    key,
                    "terminals do not receive Cmd or Meta chords",
                ))
            }
            "" => return Err(terminal_key_error(key, "empty modifier")),
            other => {
                return Err(terminal_key_error(
                    key,
                    &format!("unknown modifier {other:?}"),
                ))
            }
        };
        if *flag {
            return Err(terminal_key_error(
                key,
                &format!("repeated modifier {name:?}"),
            ));
        }
        *flag = true;
    }
    if base.is_empty() {
        return Err(terminal_key_error(key, "no key after the modifiers"));
    }
    let base_lower = base.to_lowercase();
    let single = {
        let mut chars = base.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => Some(c),
            _ => None,
        }
    };

    // `one_char` marks keys whose encoding is a single character, the only
    // keys the legacy Alt prefix applies to.
    let (bytes, one_char): (Vec<u8>, bool) = if ctrl {
        if shift {
            return Err(terminal_key_error(
                key,
                "ctrl+shift chords are not supported",
            ));
        }
        match ctrl_key_byte(&base_lower, single) {
            Some(byte) => (vec![byte], true),
            None => {
                return Err(terminal_key_error(
                    key,
                    "ctrl applies only to a-z, @ [ \\ ] ^ _ -, and space",
                ))
            }
        }
    } else if shift {
        if base_lower != "tab" {
            return Err(terminal_key_error(
                key,
                "shift is supported only as shift+tab; send the shifted character itself",
            ));
        }
        (b"\x1b[Z".to_vec(), false)
    } else {
        match base_lower.as_str() {
            "enter" | "return" => (b"\r".to_vec(), true),
            "escape" | "esc" => (b"\x1b".to_vec(), true),
            "space" => (b" ".to_vec(), true),
            "tab" => (b"\t".to_vec(), true),
            "backspace" => (b"\x7f".to_vec(), true),
            "plus" => (b"+".to_vec(), true),
            "minus" => (b"-".to_vec(), true),
            "equals" => (b"=".to_vec(), true),
            "up" | "arrowup" => (b"\x1b[A".to_vec(), false),
            "down" | "arrowdown" => (b"\x1b[B".to_vec(), false),
            "right" | "arrowright" => (b"\x1b[C".to_vec(), false),
            "left" | "arrowleft" => (b"\x1b[D".to_vec(), false),
            _ => match single {
                Some(c) => {
                    let mut buf = [0u8; 4];
                    (c.encode_utf8(&mut buf).as_bytes().to_vec(), true)
                }
                None => return Err(terminal_key_error(key, "unknown key name")),
            },
        }
    };
    if !alt {
        return Ok(bytes);
    }
    if !one_char {
        return Err(terminal_key_error(
            key,
            "alt applies only to keys that send one character",
        ));
    }
    let mut prefixed = Vec::with_capacity(bytes.len() + 1);
    prefixed.push(0x1b);
    prefixed.extend_from_slice(&bytes);
    Ok(prefixed)
}

/// Translate a key string (same vocabulary as `key_str_to_pty_bytes`) into a
/// synthesized `egui::RawInput` for the host window (`plexi host key`). Returns `None`
/// for key strings that don't map to an `egui::Key`.
/// Clipboard operations carried by a keyboard chord (matching egui-winit's
/// `is_cut_command`/`is_copy_command`/`is_paste_command` vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardChord {
    Cut,
    Copy,
    Paste,
}

/// Detects the platform clipboard chords (`cmd+x`/`cmd+c`/`cmd+v`; ctrl on
/// non-mac, where `key_str_to_egui_raw_input` already maps ctrl→command).
pub(crate) fn clipboard_chord(
    modifiers: egui::Modifiers,
    key: egui::Key,
) -> Option<ClipboardChord> {
    if !modifiers.command {
        return None;
    }
    match key {
        egui::Key::X => Some(ClipboardChord::Cut),
        egui::Key::C => Some(ClipboardChord::Copy),
        egui::Key::V => Some(ClipboardChord::Paste),
        _ => None,
    }
}

pub(crate) fn key_str_to_egui_raw_input(key: &str) -> Option<egui::RawInput> {
    let (parts, key_part): (Vec<&str>, &str) = if key == "+" {
        (Vec::new(), "+")
    } else if let Some(prefix) = key.strip_suffix("++") {
        (prefix.split('+').filter(|s| !s.is_empty()).collect(), "+")
    } else {
        let mut parts: Vec<&str> = key.split('+').collect();
        let key_part = parts.pop().unwrap_or(key);
        (parts, key_part)
    };
    let mut modifiers = egui::Modifiers::default();
    for m in &parts {
        match m.to_lowercase().as_str() {
            "ctrl" | "control" => {
                modifiers.ctrl = true;
                if !cfg!(target_os = "macos") {
                    modifiers.command = true;
                }
            }
            "shift" => modifiers.shift = true,
            "alt" => modifiers.alt = true,
            "cmd" | "command" | "meta" => {
                modifiers.mac_cmd = cfg!(target_os = "macos");
                modifiers.command = true;
            }
            _ => {}
        }
    }
    let lower = key_part.to_lowercase();
    if matches!(lower.as_str(), "*" | "asterisk") {
        modifiers.shift = true;
    }
    // Named keys use egui's `Key::from_name` vocabulary; single printable
    // chars ("a", "/", "1") and F-keys ("f5") pass through — `from_name`
    // accepts lowercase letters and punctuation chars directly.
    let name: String = match lower.as_str() {
        "enter" | "return" => "Enter".into(),
        "escape" | "esc" => "Escape".into(),
        "space" => "Space".into(),
        "backspace" => "Backspace".into(),
        "tab" => "Tab".into(),
        "delete" => "Delete".into(),
        "insert" => "Insert".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        "up" | "arrowup" => "ArrowUp".into(),
        "down" | "arrowdown" => "ArrowDown".into(),
        "left" | "arrowleft" => "ArrowLeft".into(),
        "right" | "arrowright" => "ArrowRight".into(),
        "+" | "plus" => "Plus".into(),
        "-" | "minus" => "Minus".into(),
        "=" | "equals" => "Equals".into(),
        "/" | "slash" => "Slash".into(),
        "*" | "asterisk" => "8".into(),
        f if f.starts_with('f') && f.len() > 1 && f[1..].chars().all(|c| c.is_ascii_digit()) => {
            f.to_uppercase()
        }
        other => other.into(),
    };
    let egui_key = egui::Key::from_name(&name)?;
    // Mirror egui-winit's chord translation: a physical clipboard chord never
    // reaches widgets as a raw `Key` event — it becomes `Event::Cut`/`Copy`/
    // `Paste` before egui sees it, and text surfaces consume only those
    // translated events. Replaying the raw chord would be silently dropped by
    // every text widget, so the synthetic path must translate identically.
    if let Some(chord) = clipboard_chord(modifiers, egui_key) {
        let events = match chord {
            ClipboardChord::Cut => vec![egui::Event::Cut],
            ClipboardChord::Copy => vec![egui::Event::Copy],
            ClipboardChord::Paste => {
                match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text()) {
                    Ok(contents) => {
                        let contents = contents.replace("\r\n", "\n");
                        if contents.is_empty() {
                            vec![]
                        } else {
                            vec![egui::Event::Paste(contents)]
                        }
                    }
                    Err(error) => {
                        log::warn!(
                            "pane_ipc: paste chord: clipboard read failed, delivering no event: {error}"
                        );
                        vec![]
                    }
                }
            }
        };
        log::info!(
            "pane_ipc: clipboard chord {chord:?} translated to {} egui event(s)",
            events.len()
        );
        return Some(egui::RawInput {
            events,
            modifiers,
            ..Default::default()
        });
    }
    let mut events = vec![egui::Event::Key {
        key: egui_key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }];
    // Real keyboard input also emits an `Event::Text` for printable chars
    // (search fields and text inputs read Text, not Key). Mirror that unless
    // a chord modifier is held.
    if !modifiers.ctrl && !modifiers.command && !modifiers.mac_cmd && !modifiers.alt {
        let text = match lower.as_str() {
            "space" => Some(" ".to_string()),
            "*" | "asterisk" => Some("*".to_string()),
            "plus" => Some("+".to_string()),
            "minus" => Some("-".to_string()),
            "equals" => Some("=".to_string()),
            "slash" => Some("/".to_string()),
            _ => {
                let mut chars = key_part.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) if !ch.is_control() => Some(if modifiers.shift {
                        ch.to_uppercase().to_string()
                    } else {
                        ch.to_string()
                    }),
                    _ => None,
                }
            }
        };
        if let Some(t) = text {
            events.push(egui::Event::Text(t));
        }
    }
    events.push(egui::Event::Key {
        key: egui_key,
        physical_key: None,
        pressed: false,
        repeat: false,
        modifiers,
    });
    Some(egui::RawInput {
        events,
        modifiers,
        ..Default::default()
    })
}

#[cfg(test)]
pub(crate) mod tests;
