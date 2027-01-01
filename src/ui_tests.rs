//! Semantic UI regression tests using egui_kittest.
//!
//! # Architecture
//!
//! `PlexiUiHarness` wraps `PlexiApp` inside egui_kittest's `Harness` using the
//! `new_eframe` constructor — PlexiApp receives the egui::Context from kittest's
//! `CreationContext`, which is the same context used for every subsequent frame.
//!
//! After each `step()`, the accessibility tree is updated and semantic queries
//! are available via `h.harness().get_by_label("...")`. State assertions use
//! `h.harness().state()` which returns `&PlexiApp`.
//!
//! # Screenshot support
//!
//! `render()` returns an `image::RgbaImage` via wgpu Metal offscreen rendering.
//! On macOS this is fully headless — no display required. Save with:
//! ```
//! h.save_screenshot(&evidence_png!()).unwrap();
//! ```
//!
//! # State isolation
//!
//! `PlexiApp::new_for_test` uses `PlexiConfig::default()` (no disk reads) and
//! `temp_dir()` as the workspace root. `save_workspace()` writes to
//! `~/.plexi-<binary-hash>/` — a throwaway dir separate from `~/.plexi-alpha/`.
//!
//! # PTY requirement
//!
//! `split_focused` and `new_context` spawn real terminal panes. Pass on macOS
//! local dev; tag `#[ignore]` for headless CI without PTY support.

#[cfg(test)]
mod harness_hook;

use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::PlexiApp;
use plexi_host_model::model::PaneId;

/// `PlexiApp` inside egui_kittest's harness, which adds label queries.
pub struct PlexiUiHarness {
    inner: egui_kittest::Harness<'static, PlexiApp>,
    workspace: tempfile::TempDir,
    _profile_guard: Option<crate::config::TestProfileDirGuard>,
    _profile_dir: tempfile::TempDir,
}

/// A private profile, unless the test already set one.
fn profile() -> (tempfile::TempDir, Option<crate::config::TestProfileDirGuard>) {
    let dir = tempfile::tempdir().expect("UI harness profile");
    let guard = crate::config::test_profile_dir_override()
        .is_none()
        .then(|| crate::config::set_test_profile_dir(dir.path().to_path_buf()));
    (dir, guard)
}

impl PlexiUiHarness {
    pub fn new() -> Self {
        Self::new_sized(800.0, 600.0)
    }

    /// Create a harness with an explicit surface size. Use for screenshot
    /// tests — the default kittest surface is too small for pane chrome and
    /// plugin content to be legible in the saved PNG.
    pub fn new_sized(width: f32, height: f32) -> Self {
        Self::new_sized_ppp(width, height, 1.0)
    }

    /// Create a harness with an explicit surface size and `pixels_per_point`.
    /// Use `ppp: 2.0` for HiDPI screenshot tests — pixel-grid regressions
    /// (half-resolution surfaces, off-grid galley origins) are invisible at
    /// the default ppp of 1.0.
    pub fn new_sized_ppp(width: f32, height: f32, ppp: f32) -> Self {
        Self::new_sized_config(width, height, ppp, Default::default())
    }

    fn new_sized_config(
        width: f32,
        height: f32,
        ppp: f32,
        config: crate::config::PlexiConfig,
    ) -> Self {
        let (profile_dir, profile_guard) = profile();
        let workspace = tempfile::tempdir().expect("UI harness workspace");
        let root = workspace.path().to_path_buf();
        let frame_tick = Arc::new(AtomicU64::new(0));
        let pane_block = crate::testing::reserve_pane_id_block();
        let harness = egui_kittest::Harness::builder()
            .with_size(egui::Vec2::new(width, height))
            .with_pixels_per_point(ppp)
            .build_eframe(move |cc| {
                let (mut app, _ipc_tx) =
                    PlexiApp::new_for_test_with_config(cc.egui_ctx.clone(), frame_tick, config);
                app.router.get_mut(0).root = root;
                app.host.seed_next_pane_id(pane_block);
                app
            });
        Self {
            inner: harness,
            workspace,
            _profile_guard: profile_guard,
            _profile_dir: profile_dir,
        }
    }

    /// Harness for a `phys_w` x `phys_h` PHYSICAL-pixel window at UI scale
    /// `scale`: the logical surface ends up `phys / scale` points and egui's
    /// zoom factor is `scale`.
    pub fn new_sized_scaled(phys_w: f32, phys_h: f32, scale: f32) -> Self {
        Self::new_sized_scaled_with_config(phys_w, phys_h, scale, Default::default())
    }

    pub fn new_sized_scaled_with_config(
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        config: crate::config::PlexiConfig,
    ) -> Self {
        // Start at zoom 1.0 with the physical size; egui rescales the screen
        // rect to `phys / scale` on the pass that changes the zoom factor,
        // exactly as it does for a real window.
        let mut h = Self::new_sized_config(phys_w, phys_h, 1.0, config);
        h.with_app_mut(|app| app.ui_scale = scale);
        h.run_steps(3);
        h
    }

    /// Advance one frame. Uses `step()` — PlexiApp continuously requests
    /// repaints (animations), which would cause `run()` to exceed its 4-step
    /// stability limit.
    pub fn step(&mut self) -> &mut Self {
        self.inner.step();
        self
    }

    /// Advance `n` frames.
    pub fn run_steps(&mut self, n: usize) -> &mut Self {
        self.inner.run_steps(n);
        self
    }

    /// Access the kittest Harness directly for semantic queries:
    /// `h.harness().get_by_label("Split")`, `h.harness().state()`, etc.
    pub fn harness(&mut self) -> &mut egui_kittest::Harness<'static, PlexiApp> {
        &mut self.inner
    }

    /// Render the current frame to an RGBA image via wgpu Metal offscreen
    /// rendering. Fully headless on macOS — no display needed.
    pub fn render(&mut self) -> Result<image::RgbaImage, String> {
        self.inner.render()
    }

    /// Convenience: render and save to a PNG file.
    pub fn save_screenshot(&mut self, path: &str) -> Result<(), String> {
        let img = self.render()?;
        img.save(path).map_err(|e| e.to_string())
    }

    // ── Typed state helpers ───────────────────────────────────────────────────

    /// Mutably access PlexiApp to set up state before assertions.
    pub fn with_app_mut<F, R>(&mut self, f: F) -> R
    where
        F: FnOnce(&mut PlexiApp) -> R,
    {
        f(self.inner.state_mut())
    }

    /// Read-only access to PlexiApp state for assertions.
    pub fn with_app<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&PlexiApp) -> R,
    {
        f(self.inner.state())
    }

    /// Fresh directory owned by this harness. Scenes use it when an open step
    /// omits `cwd`, keeping native plugin state out of the developer's workspace.
    pub fn workspace_root(&self) -> &Path {
        self.workspace.path()
    }

    /// Focus a pane through the same navigation path used by host commands.
    pub fn focus_pane(&mut self, pane_id: PaneId) -> Result<(), String> {
        if self.with_app_mut(|app| app.pane_navigate(pane_id)) {
            Ok(())
        } else {
            Err(format!("pane {pane_id} no longer exists"))
        }
    }




}

/// Where this test's screenshot evidence goes: `/tmp/plexi_<test fn>.png`,
/// with the name taken from the enclosing function rather than typed out, so
/// a renamed test cannot leave a stale filename behind and every artifact
/// this file writes is reachable by one `rm /tmp/plexi_*.png` (the cleanup
/// TESTING.md's visual-review step prescribes). Pass a suffix to distinguish
/// several shots from one test: `evidence_png!("_ppp2")`.
///
/// Screenshots are a human review artifact, so the file deliberately survives
/// a passing run — the reviewer reads it, then deletes it.
#[cfg(test)]
macro_rules! evidence_png {
    () => {
        $crate::ui_tests::evidence_png_path($crate::ui_tests::enclosing_fn_name!(), "")
    };
    ($suffix:expr) => {
        $crate::ui_tests::evidence_png_path($crate::ui_tests::enclosing_fn_name!(), &$suffix)
    };
}

/// The unqualified name of the function this expands inside.
#[cfg(test)]
macro_rules! enclosing_fn_name {
    () => {{
        fn probe() {}
        fn name_of<T>(_: T) -> &'static str {
            std::any::type_name::<T>()
        }
        let path = name_of(probe);
        // `…::the_test::{{closure}}::probe` → `the_test`.
        path.strip_suffix("::probe")
            .unwrap_or(path)
            .trim_end_matches("::{{closure}}")
            .rsplit("::")
            .next()
            .unwrap_or(path)
    }};
}

#[cfg(test)]
pub(crate) use enclosing_fn_name;

#[cfg(test)]
pub(crate) fn evidence_png_path(test_name: &str, suffix: &str) -> String {
    let name = format!("plexi_{test_name}{suffix}.png");
    if cfg!(windows) {
        return std::env::temp_dir().join(name).display().to_string();
    }
    format!("/tmp/{name}")
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::FocusKind;
    
    use crate::host::pane::Pane;
    use egui_kittest::kittest::Queryable;

    /// Queue `events` the way `plexi host key` does, step, and prove `raw_input_hook` delivered the batch
    /// on a frame it marked synthetic, so a dialog that ignores it refused it
    /// rather than missed it.
    fn injected(h: &mut PlexiUiHarness, events: Vec<egui::Event>) {
        h.with_app_mut(|app| {
            let batch = egui::RawInput {
                events,
                ..Default::default()
            };
            app.queue_host_key("test", batch, "");
        });
        h.step();
        assert!(
            h.with_app(|app| app.pending_host_keys.is_empty() && app.synthetic_input_frame),
            "the injected batch was not delivered as synthetic input"
        );
        h.run_steps(2);
    }

    fn key_tap(key: egui::Key) -> Vec<egui::Event> {
        [true, false]
            .map(|pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            })
            .into()
    }

    /// A primary click at the center of a kittest node rect (physical
    /// pixels), as `pane click` queues it.
    fn injected_click(h: &PlexiUiHarness, physical: egui::Rect) -> Vec<egui::Event> {
        let pos = physical.center() / h.with_app(|app| app.ctx.pixels_per_point());
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(pos), button(true), button(false)]
    }

    fn apply_fixture_theme(h: &mut PlexiUiHarness, theme: &str) {
        h.with_app_mut(|app| {
            let cfg = crate::ui::theme::preset_colors(theme).unwrap();
            app.colors = crate::ui::theme::Colors::from_config(&cfg);
            app.theme = crate::ui::theme::terminal_theme(
                &cfg,
                crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
            );
            crate::ui::theme::setup_style(&app.ctx, &app.colors);
        });
    }

    fn assert_inside(what: &str, scale: f32, rect: egui::Rect, screen: egui::Rect) {
        let tol = 0.75;
        assert!(
            rect.min.x >= screen.min.x - tol
                && rect.min.y >= screen.min.y - tol
                && rect.max.x <= screen.max.x + tol
                && rect.max.y <= screen.max.y + tol,
            "{what} {rect:?} leaves logical screen {screen:?} at scale {scale}"
        );
    }

    fn ui_scale_area_rect(h: &PlexiUiHarness, id: &str) -> egui::Rect {
        h.with_app(|app| {
            app.ctx
                .memory(|m| m.area_rect(egui::Id::new(id).with("overlay")))
                .unwrap_or_else(|| panic!("modal area {id} not shown"))
        })
    }

    fn add_focused_pane(h: &mut PlexiUiHarness) -> plexi_host_model::model::PaneId {
        let active_window = h.with_app(|app| app.active_window);
        add_focused_pane_to_window(h, active_window)
    }

    fn add_focused_pane_to_window(h: &mut PlexiUiHarness, window_index: usize) -> PaneId {
        h.with_app_mut(|app| app.add_focused_test_pane(window_index))
    }





    fn assert_layout_surface(h: &PlexiUiHarness, surface: &str) {
        h.with_app(|app| {
            let reports = crate::ui::layout_report::snapshot(&app.ctx);
            assert!(
                reports.iter().any(|r| r.surface == surface),
                "missing {surface}"
            );
            let errors: Vec<_> = reports.iter().flat_map(|r| r.violations()).collect();
            assert!(errors.is_empty(), "{errors:?}");
        });
    }

    /// Ask to close the active context, as its close command does.
    fn seed_context_close_confirm(h: &mut PlexiUiHarness) {
        h.with_app_mut(|app| {
            app.new_context();
            app.add_focused_test_pane(app.active_window);
            let context = app.router.active().context_id;
            app.close_context_action(context).unwrap();
        });
        // Two steps for the egui Area sizing pass.
        h.run_steps(2);
    }




    /// The label of the widget holding keyboard focus, matched by rect
    /// against the labels a modal can show.
    fn focused_label(h: &mut PlexiUiHarness, labels: &[&str]) -> Option<String> {
        let focused = h.with_app(|app| {
            app.ctx
                .memory(|m| m.focused())
                .and_then(|id| app.ctx.read_response(id))
                .map(|r| r.rect)
        })?;
        labels
            .iter()
            .find(|label| {
                h.harness()
                    .query_by_label(label)
                    .is_some_and(|node| node.rect().intersects(focused))
            })
            .map(|label| label.to_string())
    }

    fn tab(h: &mut PlexiUiHarness, shift: bool) {
        let modifiers = if shift {
            egui::Modifiers::SHIFT
        } else {
            egui::Modifiers::NONE
        };
        h.harness().key_press_modifiers(modifiers, egui::Key::Tab);
        h.run_steps(2);
    }

    /// The `modal_action` hit rects of the open modal, in paint order.
    fn modal_action_hits(h: &mut PlexiUiHarness) -> Vec<egui::Rect> {
        h.with_app(|app| {
            crate::ui::layout_report::snapshot(&app.ctx)
                .into_iter()
                .filter(|r| r.surface == "modal_action")
                .flat_map(|r| r.actions)
                .map(|a| a.hit)
                .collect()
        })
    }

    /// Resize the window and let the modal settle; returns whether the
    /// action buttons stack (no two share a top edge).
    fn resize_settle(h: &mut PlexiUiHarness, width: f32) -> bool {
        h.harness().set_size(egui::vec2(width, 640.0));
        h.run_steps(3);
        let hits = modal_action_hits(h);
        assert!(hits.len() >= 2, "{hits:?}");
        hits.windows(2).all(|w| w[0].top() != w[1].top())
    }


    mod crispness_gate;
    mod dialogs;
    mod layout;
    mod palette;
    mod pane_chrome;
    mod scale_and_shortcuts;
    mod sidebar;
    mod terminal;
    mod terminal_inset;
    mod titlebar;
    mod update_status;
}
