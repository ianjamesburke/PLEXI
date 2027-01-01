//! HostHarness: the whole app in a headless `egui::Context`. Input goes in as
//! `RawInput`, requests go in as the command socket delivers them, and every
//! pane is a real terminal running a real shell.

use crate::app::PlexiApp;
use crate::config::set_test_profile_dir;
use crate::host::pane::Pane;
use egui::RawInput;
use plexi_host_model::model::PaneId;
use plexi_protocol::HostRequest;
use std::sync::{atomic::AtomicU64, Arc};

pub(crate) mod reply;
pub(crate) mod source_tree;
pub(crate) mod test_log;
mod timeout;
pub(crate) use timeout::load_aware_timeout;


static NEXT_TEST_PANE_ID_BLOCK: AtomicU64 = AtomicU64::new(100);

/// Reserve a block of pane ids for one test host, so two hosts in one test
/// process never give two panes the same id.
pub(crate) fn reserve_pane_id_block() -> u64 {
    NEXT_TEST_PANE_ID_BLOCK.fetch_add(10_000, std::sync::atomic::Ordering::SeqCst)
}



/// A private, per-process directory for a test fixture that needs a real
/// context or workspace root.
///
/// Never hand a fixture `std::env::temp_dir()` itself. Opening a context at a
/// root makes the host write workspace state under it — `<root>/.plexi*/` —
/// and on Linux `temp_dir()` is the shared `/tmp`, the parent of every
/// `tempfile::tempdir()` in the suite. One such fixture turns `/tmp` into a
/// workspace and the workspace-resolution tests then fail on every later run,
/// on a machine where nothing changed. macOS hides this: `temp_dir()` is a
/// private per-user dir there.
#[cfg(test)]
pub(crate) fn scratch_context_root(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("plexi-scratch-{label}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub struct HostHarness {
    pub app: PlexiApp,
    /// The same context `app` holds.
    ctx: egui::Context,
    /// Delivers requests as the command socket does.
    pub ipc_tx: crate::app::ui_mailbox::UiMailbox<HostRequest>,
    /// Clipboard writes, opened links and so on from the last frame.
    pub last_platform_output: egui::PlatformOutput,
    pub last_full_output: Option<egui::FullOutput>,
    /// When the most recent pass, visible or hidden, asked egui for the next
    /// one: `Duration::MAX` means an idle host runs no further pass.
    pub last_repaint_delay: std::time::Duration,
    renderer: egui_kittest::LazyRenderer,
    /// Removes the profile on drop when the harness made it.
    _profile_dir: Option<tempfile::TempDir>,
    _workspace_dir: tempfile::TempDir,
    profile_path: std::path::PathBuf,
    _profile_guard: crate::config::TestProfileDirGuard,
}

impl HostHarness {
    /// An app with one empty page, a private profile and a private folder.
    pub fn new() -> Self {
        test_log::install();
        let profile_dir = tempfile::TempDir::new().expect("test profile");
        let path = profile_dir.path().to_path_buf();
        let guard = set_test_profile_dir(path.clone());
        Self::build(path, Some(profile_dir), guard, Default::default())
    }

    /// Start from a profile the test owns, restoring whatever workspace it
    /// holds the way a launch does.
    pub fn from_profile_dir(profile_dir: impl Into<std::path::PathBuf>) -> Self {
        test_log::install();
        let path = profile_dir.into();
        let guard = set_test_profile_dir(path.clone());
        let config = crate::config::PlexiConfig::load();
        let mut harness = Self::build(path, None, guard, config);
        harness.app.restore_saved_workspace();
        harness
    }

    fn build(
        profile_path: std::path::PathBuf,
        profile_dir: Option<tempfile::TempDir>,
        guard: crate::config::TestProfileDirGuard,
        config: crate::config::PlexiConfig,
    ) -> Self {
        let workspace_dir = tempfile::TempDir::new().expect("test workspace");
        let ctx = egui::Context::default();
        let (mut app, ipc_tx) =
            PlexiApp::new_for_test_with_config(ctx.clone(), Arc::new(AtomicU64::new(0)), config);
        app.router.get_mut(0).root = workspace_dir.path().to_path_buf();
        app.host.seed_next_pane_id(reserve_pane_id_block());
        Self {
            app,
            ctx,
            ipc_tx,
            last_platform_output: egui::PlatformOutput::default(),
            last_full_output: None,
            last_repaint_delay: std::time::Duration::MAX,
            renderer: egui_kittest::LazyRenderer::default(),
            _profile_dir: profile_dir,
            profile_path,
            _workspace_dir: workspace_dir,
            _profile_guard: guard,
        }
    }

    pub fn profile_dir(&self) -> &std::path::Path {
        &self.profile_path
    }


    /// Put a running terminal in the first page.
    pub fn add_test_pane(&mut self) -> PaneId {
        self.app.add_test_pane().1
    }

    // ── Frame pump ───────────────────────────────────────────────────────────

    /// Run one egui frame with the given raw input.
    ///
    /// Mirrors eframe's visible-window pass: `raw_input_hook`, then `logic`,
    /// then `ui` inside one egui pass — the same order
    /// `epi_integration::update` uses. One pass; see [`Self::frame_pass`].
    pub fn frame(&mut self, input: RawInput) -> &mut Self {
        self.frame_pass(input)
    }

    /// Exactly one eframe pass for one delivery. Tests cut between deliveries
    /// here, so it must never drain input held for later passes.
    pub fn frame_pass(&mut self, mut input: RawInput) -> &mut Self {
        let app = &mut self.app;
        use eframe::App;
        app.raw_input_hook(&self.ctx, &mut input);
        let full_output = self.ctx.run_ui(input, |ui| {
            app.logic(ui.ctx(), &mut eframe::Frame::_new_kittest());
            app.ui(ui, &mut eframe::Frame::_new_kittest());
        });
        use egui_kittest::TestRenderer;
        self.renderer.handle_delta(&full_output.textures_delta);
        self.last_platform_output = full_output.platform_output.clone();
        self.last_repaint_delay = root_repaint_delay(&full_output);
        self.last_full_output = Some(full_output);
        self
    }

    /// Run one egui pass the way eframe runs it for a *hidden* window
    /// (minimized, or fully occluded by other windows): `raw_input_hook` and
    /// `App::logic` only — `App::ui` runs only while injected input is queued
    /// (stint 2141), and paints nothing. External servicing
    /// (pane IPC, spawn queue, PTY events, shutdown) must complete on these
    /// passes alone; anything only drained in `ui` wedges until the window is
    /// next uncovered.
    pub fn hidden_frame(&mut self) -> &mut Self {
        self.hidden_frame_with(Vec::new())
    }

    /// A hidden pass that also delivers `events`.
    pub fn hidden_frame_with(&mut self, events: Vec<egui::Event>) -> &mut Self {
        let app = &mut self.app;
        use eframe::App;
        let viewport_id = egui::ViewportId::ROOT;
        let mut input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events,
            ..Default::default()
        };
        input.viewports.entry(viewport_id).or_default().occluded = Some(true);
        // As the patched eframe does: `ui` runs, unpainted, while the app
        // holds injected input (`App::wants_hidden_ui_pass`).
        let run_ui = app.wants_hidden_ui_pass();
        app.raw_input_hook(&self.ctx, &mut input);
        let full_output = self.ctx.run_ui(input, |ui| {
            app.logic(ui.ctx(), &mut eframe::Frame::_new_kittest());
            if run_ui {
                app.ui(ui, &mut eframe::Frame::_new_kittest());
            }
        });
        use egui_kittest::TestRenderer;
        self.renderer.handle_delta(&full_output.textures_delta);
        self.last_repaint_delay = root_repaint_delay(&full_output);
        self.last_platform_output = full_output.platform_output;
        self
    }

    /// Run hidden passes only when the previous pass scheduled one, sleeping
    /// its requested delay first: an idle, occluded host with no input. Stops
    /// when a pass schedules nothing and returns how many passes ran; panics
    /// past `max_passes`, which means the host never goes idle.
    pub fn run_scheduled_hidden_frames(&mut self, max_passes: u32) -> u32 {
        for passes in 0..=max_passes {
            if self.last_repaint_delay == std::time::Duration::MAX {
                return passes;
            }
            std::thread::sleep(self.last_repaint_delay);
            self.hidden_frame();
        }
        panic!(
            "host still scheduling passes after {max_passes} (last delay {:?})",
            self.last_repaint_delay
        );
    }

    /// Run `n` hidden-window passes. See [`Self::hidden_frame`].
    pub fn run_hidden_frames(&mut self, n: u32) -> &mut Self {
        for _ in 0..n {
            self.hidden_frame();
        }
        self
    }

    /// Run `n` idle frames (no input events).
    pub fn run_frames(&mut self, n: u32) -> &mut Self {
        for _ in 0..n {
            self.frame(RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            });
        }
        self
    }

    /// Number of panes in the active window.
    pub fn pane_count(&self) -> usize {
        self.app.windows[self.app.active_window].panes.len()
    }

    /// Number of windows in the active window list.
    pub fn window_count(&self) -> usize {
        self.app.windows.len()
    }

    /// Stint 1230: assert that `windows[window]` is settled after a tree
    /// mutation, with no frame run in between. Settled means the tree is
    /// already in the host's simplified form (so egui's per-frame simplify
    /// cannot re-id a tile under the window's focus), `focused_pane` and any
    /// `zoomed_pane` name `Tile::Pane` tiles of that tree, and the workspace
    /// saves. `step` names the mutation in failure messages.
    pub fn assert_window_settled(&mut self, window: usize, step: &str) {
        let win = &self.app.windows[window];
        let mut simplified = win.tree.clone();
        simplified.simplify(&crate::spatial::tiling::host_simplification_options());
        assert!(
            simplified == win.tree,
            "{step}: window {window} tree is not simplified; the next frame would re-id its tiles"
        );
        let is_pane = |tile: egui_tiles::TileId| {
            matches!(win.tree.tiles.get(tile), Some(egui_tiles::Tile::Pane(_)))
        };
        assert!(
            win.focused_pane.is_some_and(is_pane),
            "{step}: window {window} focused_pane {:?} must be a Tile::Pane",
            win.focused_pane
        );
        assert!(
            win.zoomed_pane.is_none_or(is_pane),
            "{step}: window {window} zoomed_pane {:?} must be a Tile::Pane",
            win.zoomed_pane
        );
        assert!(
            self.app.save_workspace_now(),
            "{step}: workspace save failed for window {window}"
        );
    }

    /// Focus a pane by PaneId, looking up its TileId in the active window's
    /// tile tree. No-op if the pane has no corresponding tile.
    pub fn focus_pane(&mut self, pane_id: PaneId) -> &mut Self {
        let win = &mut self.app.windows[self.app.active_window];
        let tile_id = win.tree.tiles.iter().find_map(|(tid, tile)| {
            if let egui_tiles::Tile::Pane(pid) = tile {
                if *pid == pane_id {
                    Some(tid)
                } else {
                    None
                }
            } else {
                None
            }
        });
        if tile_id.is_some() {
            win.focused_pane = tile_id.copied();
        } else {
            win.focused_pane = None;
        }
        self
    }

    /// Split off a terminal, focus it, and run enough frames for it to hold
    /// egui focus and its Tab and Escape lock, which needs a prior frame with
    /// focus.
    pub fn add_focused_terminal(&mut self) -> PaneId {
        if self.app.windows[0].tree.root.is_none() {
            let pane = self.add_test_pane();
            self.focus_pane(pane);
        } else if self.app.windows[0].focused_pane.is_none() {
            let root = self.app.windows[0].tree.root.unwrap();
            self.app.windows[0].focused_pane = self.app.windows[0].find_first_pane_in(root);
        }
        self.run_frames(1);
        let pane = self.app.split_focused(true).expect("the split starts a terminal");
        self.focus_pane(pane);
        self.run_frames(3);
        pane
    }

    /// The pane with this id, in any page.
    pub fn pane(&mut self, pane_id: PaneId) -> &mut Pane {
        self.app
            .windows
            .iter_mut()
            .find_map(|window| window.panes.get_mut(&pane_id))
            .expect("the pane exists")
    }


    /// A pane's terminal, for input-tap assertions that a key reached it.
    pub fn terminal_backend(&mut self, pane_id: PaneId) -> &mut egui_term::TerminalBackend {
        &mut self.pane(pane_id).backend
    }

    /// Run one frame delivering a single key press (with modifiers) through the
    /// production `RawInput` path — the same route a physical keystroke takes.
    pub fn press_key(&mut self, key: egui::Key, modifiers: egui::Modifiers) -> &mut Self {
        self.frame(RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            modifiers,
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        })
    }

    /// Render the current frame's output to a PNG file using wgpu offscreen rendering.
    pub fn render_png(&mut self, path: impl AsRef<std::path::Path>) -> Result<(), String> {
        let full_output = self
            .last_full_output
            .as_ref()
            .ok_or_else(|| "render_png: no frame rendered yet".to_string())?;
        use egui_kittest::TestRenderer;
        let img = self.renderer.render(&self.ctx, full_output)?;
        img.save(path.as_ref())
            .map_err(|e| format!("failed to save PNG: {e}"))
    }

    /// Deliver a request as the command socket does.
    pub fn inject_ipc(&self, cmd: HostRequest) -> &Self {
        let _ = self.ipc_tx.send(cmd);
        self
    }
}

#[cfg(all(test, unix))]
mod desktop_launch_tests;
#[cfg(all(test, unix))]
mod injected_input_tests;
#[cfg(test)]
mod occluded_input_tests;
#[cfg(test)]
mod flow_tests;
#[cfg(test)]
mod harness_tests;
#[cfg(all(test, unix))]
mod host_launch_env_tests;

#[cfg(test)]
mod cli_operation_tests;

#[cfg(test)]
mod profile_isolation_tests {
    use super::HostHarness;

    #[test]
    fn host_harness_profile_dir_is_not_in_home() {
        let _h = HostHarness::new();
        let dir = crate::config::config_dir();
        let home = dirs::home_dir().expect("no home dir");
        assert!(
            !dir.starts_with(&home),
            "config_dir() must not point into $HOME inside HostHarness, got: {}",
            dir.display()
        );
    }
}

fn root_repaint_delay(output: &egui::FullOutput) -> std::time::Duration {
    output
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map_or(std::time::Duration::MAX, |viewport| viewport.repaint_delay)
}
