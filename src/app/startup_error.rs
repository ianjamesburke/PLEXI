//! The window a GUI launch shows when profile initialization fails, so the
//! user sees why Plexi did not open instead of watching the app bounce and quit.
//!
//! It runs before `PlexiApp` exists and owns no host state: a [`StartupErrorView`]
//! in, a process exit with status 1 out. Command-line launches keep their
//! stderr line and never open a window.
use std::path::Path;

use crate::app::host_instance::HostInstance;
use crate::config::{ProfileInitError, ProfileInitLock};
use crate::ui::button::ButtonKind;
use crate::ui::dialog::{ActionModal, DialogAction, DialogShortcut};
use crate::ui::text::{self, Side};
use crate::ui::theme::Colors;
use crate::ui::{style, typography};

/// The minimum height keeps the action row on screen: the modal scrolls its
/// body, so a window shorter than the content would hide Quit.
const WINDOW_SIZE: [f32; 2] = [640.0, 520.0];
const WINDOW_MIN_SIZE: [f32; 2] = [380.0, 480.0];

/// A GUI launch opens the window only when the process is the foreground host.
/// A command-line invocation reports on stderr, and a background host was
/// started by a command that already reported the failure.
pub(crate) fn shows_window(is_host_startup: bool, background: bool) -> bool {
    is_host_startup && !background
}

/// Plain-language content of the startup error: what failed, where, why, and
/// what to do. Holds no file contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartupErrorView {
    pub(crate) title: String,
    pub(crate) file: Option<String>,
    pub(crate) reason: String,
    pub(crate) fix: Option<String>,
    pub(crate) reassurance: Option<String>,
    pub(crate) log_path: String,
}

impl StartupErrorView {
    pub(crate) fn from_error(error: &ProfileInitError, log_path: &Path) -> Self {
        let log_path = log_path.display().to_string();
        match error {
            ProfileInitError::RetiredLayout(error) => Self {
                title: "Plexi cannot read your old plugins".into(),
                file: Some(error.path.display().to_string()),
                reason: error.reason.clone(),
                fix: Some(error.fix.clone()),
                reassurance: Some("Nothing was moved or changed.".into()),
                log_path,
            },
            ProfileInitError::Format(refusal) => Self {
                title: "Plexi cannot open this profile's saved data".into(),
                file: None,
                reason: plain_text(&refusal.to_string()),
                fix: None,
                reassurance: Some("Nothing was moved or changed.".into()),
                log_path,
            },
            ProfileInitError::UnsafeProfile(message) | ProfileInitError::Other(message) => Self {
                title: "Plexi could not prepare its profile".into(),
                file: None,
                reason: plain_text(message),
                fix: None,
                reassurance: None,
                log_path,
            },
        }
    }

    /// The host could not take its profile lock at all (for example a
    /// profile on a file system without locks), so it cannot tell whether
    /// another Plexi already runs there.
    pub(crate) fn host_lock_failure(reason: &str, log_path: &Path) -> Self {
        Self {
            title: "Plexi could not check for another running copy".into(),
            file: None,
            reason: plain_text(reason),
            fix: Some(
                "Keep the Plexi profile on a local disk that supports file locks, then open Plexi again."
                    .into(),
            ),
            reassurance: Some("Nothing was moved or changed.".into()),
            log_path: log_path.display().to_string(),
        }
    }

    /// Everything on screen as plain text, for the Copy details action.
    pub(crate) fn details(&self) -> String {
        let mut lines = vec![self.title.clone()];
        if let Some(file) = &self.file {
            lines.push(format!("File: {file}"));
        }
        lines.push(format!("Reason: {}", self.reason));
        if let Some(fix) = &self.fix {
            lines.push(format!("Fix: {fix}"));
        }
        if let Some(reassurance) = &self.reassurance {
            lines.push(reassurance.clone());
        }
        lines.push(format!("Log: {}", self.log_path));
        lines.join("\n")
    }
}

/// The window draws plain text, so Markdown code marks are dropped. The CLI
/// and log keep the original strings.
fn plain_text(text: &str) -> String {
    text.replace('`', "")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartupAction {
    Quit,
}

pub(crate) struct StartupErrorApp {
    view: StartupErrorView,
    colors: Colors,
}

impl StartupErrorApp {
    pub(crate) fn new(view: StartupErrorView, colors: Colors) -> Self {
        Self { view, colors }
    }

    /// Paint one frame. Returns the action the user chose, if any; Copy details
    /// is handled here because it needs no process decision.
    pub(crate) fn frame(&mut self, ui: &mut egui::Ui) -> Option<StartupAction> {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(self.colors.bg_darkest))
            .show_inside(ui, |_| {});
        // Given right to left: the row reads Copy details, Quit.
        let actions =
            [
                DialogAction::new("quit", "Quit", ButtonKind::Primary).shortcut(
                    DialogShortcut::new(&["Esc"], egui::Modifiers::NONE, egui::Key::Escape),
                ),
                DialogAction::new("copy", "Copy details", ButtonKind::Ghost),
            ];
        let view = &self.view;
        let colors = &self.colors;
        let response = ActionModal::new("startup_error", &view.title, &actions)
            .default_action("quit")
            .show(&ctx, colors, |ui| {
                if let Some(file) = &view.file {
                    field(ui, "File", file, true, colors);
                }
                field(ui, "What went wrong", &view.reason, false, colors);
                if let Some(fix) = &view.fix {
                    field(ui, "What to do", fix, false, colors);
                }
                if let Some(reassurance) = &view.reassurance {
                    typography::body_strong(ui, reassurance, colors);
                    ui.add_space(style::SPACE_SM);
                }
                field(ui, "Log", &view.log_path, true, colors);
            });
        if response.selected == Some("copy") {
            ctx.copy_text(self.view.details());
        }
        (response.selected == Some("quit") || response.dismissed || close_requested(&ctx))
            .then_some(StartupAction::Quit)
    }
}

fn close_requested(ctx: &egui::Context) -> bool {
    ctx.input(|input| input.viewport().close_requested())
}

/// A caption over its value. Paths elide from the left so the leaf stays
/// visible; the full text is on hover and in Copy details.
fn field(ui: &mut egui::Ui, label: &str, value: &str, is_path: bool, colors: &Colors) {
    typography::caption(ui, label, colors);
    if is_path {
        let font = egui::FontId::proportional(style::TEXT_HINT);
        let shown = text::elide(ui, value, font, ui.available_width(), Side::Leading);
        typography::body(ui, shown, colors).on_hover_text(value);
    } else {
        typography::body(ui, value, colors);
    }
    ui.add_space(style::SPACE_SM);
}

impl eframe::App for StartupErrorApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.frame(ui) == Some(StartupAction::Quit) {
            log::info!("startup_error: window dismissed, exiting with status 1");
            crate::cli::trace::exit(1);
        }
    }
}

/// Show the window until the user dismisses it. Dismissal exits the process
/// with status 1 from inside the app; this returns only if the window could
/// not be created, which the caller reports on stderr.
pub(crate) fn show(view: StartupErrorView, colors: Colors) -> eframe::Result {
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size(WINDOW_SIZE)
        .with_min_inner_size(WINDOW_MIN_SIZE)
        .with_title(env!("PLEXI_APP_TITLE"));
    let options = eframe::NativeOptions {
        run_and_return: false,
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        env!("CARGO_PKG_NAME"),
        options,
        Box::new(move |cc| {
            crate::ui::theme::setup_fonts(&cc.egui_ctx);
            crate::ui::theme::setup_style(&cc.egui_ctx, &colors);
            Ok(Box::new(StartupErrorApp::new(view, colors)))
        }),
    )
}

/// Report a failed profile initialization and exit with status 1. A CLI
/// command's (and a host lock's) failure happens before the logger exists, so
/// this brings it up, then logs the failure, prints the CLI line and, for a
/// GUI launch, opens the window.
pub(crate) fn exit_on_profile_init_failure(error: &ProfileInitError, show_window: bool) -> ! {
    // The profile log and configuration may themselves be behind the link.
    if !matches!(error, ProfileInitError::UnsafeProfile(_)) {
        let config = crate::config::PlexiConfig::load();
        let log_config = config.log.clone().unwrap_or_default();
        crate::platform::logging::init(
            log_config.level_filter().unwrap_or(log::LevelFilter::Info),
            log_config.retention_days.unwrap_or(30),
            !show_window,
        );
    }
    report_profile_init_failure(error, show_window)
}

/// Report a host's failed profile initialization and exit with status 1. The
/// host initializes after its claim, with the logger up, holding `host.lock`
/// and `initialization.lock`; both are released before the report.
pub(crate) fn report_claimed_profile_init_failure(
    error: &ProfileInitError,
    show_window: bool,
    held: (ProfileInitLock, HostInstance),
) -> ! {
    match released_then(held, || -> std::convert::Infallible {
        report_profile_init_failure(error, show_window)
    }) {}
}

/// Release `held`, then run `report`. The error window waits for dismissal:
/// a lock held across it stalls a retry's lock wait, and a held `host.lock`
/// makes presence probes report a host that has no endpoint.
fn released_then<H, T>(held: H, report: impl FnOnce() -> T) -> T {
    drop(held);
    log::info!("startup: released the profile's locks before reporting the failure");
    report()
}

/// Report a failed profile initialization once logging is running and exit
/// with status 1.
fn report_profile_init_failure(error: &ProfileInitError, show_window: bool) -> ! {
    log::error!(
        "startup: profile initialization failed, exiting with status 1 (window={show_window}): {error}"
    );
    log::logger().flush();
    if matches!(error, ProfileInitError::UnsafeProfile(_)) {
        eprintln!("WARN host: {error}");
    } else {
        eprintln!("profile initialization: {error}");
    }
    if show_window {
        let (view, colors) = match error {
            ProfileInitError::UnsafeProfile(_) => (
                StartupErrorView::from_error(error, Path::new("standard error")),
                Colors::from_config(&Default::default()),
            ),
            _ => (
                StartupErrorView::from_error(error, &crate::platform::logging::log_path()),
                crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::load()),
            ),
        };
        if let Err(window_error) = show(view, colors) {
            log::error!("startup_error: cannot open the error window: {window_error}");
            log::logger().flush();
            eprintln!("cannot open the error window: {window_error}");
        }
    }
    crate::cli::trace::exit(1)
}

/// Report a startup failure once logging is running: log at error, flush,
/// print the CLI line, open the window for a GUI launch, exit with status 1.
pub(crate) fn exit_with_startup_error(view: StartupErrorView, show_window: bool) -> ! {
    log::error!(
        "startup: {}: {} (window={show_window})",
        view.title,
        view.reason
    );
    log::logger().flush();
    eprintln!("{}: {}", view.title, view.reason);
    if show_window {
        let colors = crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::load());
        if let Err(window_error) = show(view, colors) {
            log::error!("startup_error: cannot open the error window: {window_error}");
            log::logger().flush();
            eprintln!("cannot open the error window: {window_error}");
        }
    }
    crate::cli::trace::exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Codex r2 on PR #3264: a host whose initialization failed held `host.lock`
    /// and `initialization.lock` while its error window waited, so a retry
    /// stalled on the lock and probes saw a host with no endpoint.
    #[test]
    fn a_failed_host_releases_its_locks_before_reporting() {
        use plexi_distribution::host_presence::{endpoint_in, probe, Presence};
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(dir.path().to_path_buf());
        let lock = crate::config::lock_profile_for_host_launch().unwrap();
        let Ok(crate::app::host_instance::Launch::Host(instance)) =
            crate::app::host_instance::claim(dir.path(), &endpoint_in(dir.path()), None)
        else {
            panic!("the test host did not claim its profile");
        };
        let (presence, init_lock_free) = released_then((lock, instance), || {
            let init = std::fs::File::open(dir.path().join("initialization.lock")).unwrap();
            (
                probe(dir.path(), Instant::now() + Duration::from_millis(200)),
                init.try_lock().is_ok(),
            )
        });
        assert_eq!(presence, Presence::NotRunning, "host.lock was still held");
        assert!(init_lock_free, "initialization.lock was still held");
    }

    /// Critic on PR #3133: a profile lock that cannot be taken is shown with
    /// what failed and what to do.
    #[test]
    fn host_lock_failure_names_the_reason_and_the_fix() {
        let view = StartupErrorView::host_lock_failure(
            "cannot check for a running Plexi host: lock host.lock: no locks available",
            Path::new("/tmp/plexi.log"),
        );
        assert!(
            view.title.contains("another running copy"),
            "{}",
            view.title
        );
        assert!(
            view.reason.contains("no locks available"),
            "{}",
            view.reason
        );
        assert!(view
            .fix
            .as_deref()
            .is_some_and(|fix| fix.contains("file locks")));
        assert_eq!(view.log_path, "/tmp/plexi.log");
    }

    fn retired_layout_error() -> ProfileInitError {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("apps/notes")).unwrap();
        ProfileInitError::RetiredLayout(
            crate::app::retired_layout::check(root.path()).expect_err("apps/ is retired"),
        )
    }

    #[test]
    fn window_opens_only_for_a_foreground_host_launch() {
        assert!(shows_window(true, false));
        assert!(!shows_window(true, true), "background host");
        assert!(!shows_window(false, false), "command-line invocation");
        assert!(!shows_window(false, true));
    }

    /// The window draws plain text, so it carries no Markdown code marks.
    #[test]
    fn view_names_the_path_reason_and_fix_and_reassures() {
        let view = StartupErrorView::from_error(&retired_layout_error(), Path::new("/p/plexi.log"));
        let details = view.details();
        let file = view.file.expect("file");
        assert!(file.ends_with("/apps"), "{file}");
        assert!(view.reason.contains("before Plexi 0.5"), "{}", view.reason);
        let fix = view.fix.expect("fix");
        assert!(fix.contains("Plexi 0.5.2") && fix.contains(&file), "{fix}");
        assert_eq!(
            view.reassurance.as_deref(),
            Some("Nothing was moved or changed.")
        );
        assert_eq!(view.log_path, "/p/plexi.log");
        assert!(!details.contains('`'), "{details}");
    }

    #[test]
    fn an_older_profile_format_names_the_reset_and_reassures() {
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(profile.path().join("profile-format"), "99\n").unwrap();
        let refusal = crate::config::profile_format::check(profile.path()).unwrap_err();
        let view = StartupErrorView::from_error(
            &ProfileInitError::Format(refusal),
            Path::new("/p/plexi.log"),
        );
        assert!(view.reason.contains("profile reset --data"), "{}", view.reason);
        assert!(!view.reason.contains('`'), "{}", view.reason);
        assert_eq!(view.reassurance.as_deref(), Some("Nothing was moved or changed."));
    }

    #[test]
    fn other_failures_have_no_file_or_reassurance() {
        let view = StartupErrorView::from_error(
            &ProfileInitError::Other("create /x: denied".into()),
            Path::new("/p/plexi.log"),
        );
        assert_eq!(view.title, "Plexi could not prepare its profile");
        assert!(view.file.is_none() && view.reassurance.is_none());
        assert_eq!(view.reason, "create /x: denied");
    }

    #[test]
    fn copy_details_carries_every_line_shown() {
        let view = StartupErrorView::from_error(&retired_layout_error(), Path::new("/p/plexi.log"));
        let details = view.details();
        for expected in [
            "Reason: This is the plugin folder from before Plexi 0.5",
            "Fix: Open this profile or workspace once with Plexi 0.5.2",
            "Nothing was moved or changed.",
            "Log: /p/plexi.log",
        ] {
            assert!(details.contains(expected), "{expected}\n{details}");
        }
        assert!(details.contains("File: "), "{details}");
    }

    fn harness(
        size: egui::Vec2,
        view: StartupErrorView,
    ) -> egui_kittest::Harness<'static, StartupErrorApp> {
        let colors = crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default());
        let mut initialized = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(size)
            .build_ui_state(
                move |ui, app: &mut StartupErrorApp| {
                    if !initialized {
                        // `ui-medium` binds on the frame after the fonts are set.
                        crate::ui::theme::setup_fonts(ui.ctx());
                        crate::ui::theme::setup_style(ui.ctx(), &app.colors);
                        initialized = true;
                        return;
                    }
                    app.frame(ui);
                },
                StartupErrorApp::new(view, colors),
            );
        harness.run();
        harness.run();
        harness
    }

    #[test]
    fn modal_shows_every_field_and_both_actions() {
        use egui_kittest::kittest::Queryable;
        let view = StartupErrorView::from_error(&retired_layout_error(), Path::new("/p/plexi.log"));
        let h = harness(egui::vec2(720.0, 520.0), view);
        h.get_by_label("Plexi cannot read your old plugins");
        h.get_by_label_contains("before Plexi 0.5");
        h.get_by_label_contains("Plexi 0.5.2");
        h.get_by_label("Nothing was moved or changed.");
        h.get_by_label_contains("Copy details");
        h.get_by_label_contains("Quit");
    }

    /// Run the window under a harness, apply one interaction, and return what
    /// the app asked the process to do.
    fn drive(interact: impl FnOnce(&mut egui_kittest::Harness<'_>)) -> Option<StartupAction> {
        let view = StartupErrorView::from_error(&retired_layout_error(), Path::new("/p/plexi.log"));
        let colors = crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default());
        let mut app = StartupErrorApp::new(view, colors);
        let seen = std::cell::RefCell::new(None);
        let mut initialized = false;
        {
            let mut h = egui_kittest::Harness::builder()
                .with_size(egui::vec2(720.0, 560.0))
                .build_ui(|ui| {
                    if !initialized {
                        crate::ui::theme::setup_fonts(ui.ctx());
                        crate::ui::theme::setup_style(ui.ctx(), &app.colors);
                        initialized = true;
                        return;
                    }
                    if let Some(action) = app.frame(ui) {
                        *seen.borrow_mut() = Some(action);
                    }
                });
            h.run();
            h.run();
            assert!(seen.borrow().is_none(), "no action before any interaction");
            interact(&mut h);
            h.run();
        }
        seen.into_inner()
    }

    #[test]
    fn quit_button_requests_exit() {
        use egui_kittest::kittest::Queryable;
        let action = drive(|h| h.get_by_label_contains("Quit").click());
        assert_eq!(action, Some(StartupAction::Quit));
    }

    #[test]
    fn escape_requests_exit() {
        let action = drive(|h| h.key_press(egui::Key::Escape));
        assert_eq!(action, Some(StartupAction::Quit));
    }

    fn shot(size: egui::Vec2, test_name: &str) {
        let view = StartupErrorView::from_error(
            &retired_layout_error(),
            Path::new("/Users/someone/.plexi-beta/plexi.log"),
        );
        let mut h = harness(size, view);
        h.render()
            .expect("render")
            .save(crate::ui_tests::evidence_png_path(test_name, ""))
            .expect("save screenshot");
    }

    #[test]
    fn screenshot_startup_error_normal_width() {
        shot(
            egui::vec2(720.0, 520.0),
            "screenshot_startup_error_normal_width",
        );
    }

    #[test]
    fn screenshot_startup_error_narrow_width() {
        // The window's minimum size: the narrowest and shortest a user can make it.
        shot(
            egui::vec2(WINDOW_MIN_SIZE[0], WINDOW_MIN_SIZE[1]),
            "screenshot_startup_error_narrow_width",
        );
    }
}
