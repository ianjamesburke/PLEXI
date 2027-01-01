//! A pane: one terminal, its process, and the facts the host shows about it.

use egui_term::{BackendSettings, PtyEvent, TerminalBackend};
use plexi_host_model::model::PaneId;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

/// How a terminal process ended, as the PTY adapter observed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(crate) enum ExitStatus {
    Code(i32),
    Signal(i32),
    /// The PTY adapter did not observe a kernel exit status.
    Unknown,
}

impl ExitStatus {
    /// True when the process ended with a non-zero exit code or a signal.
    pub(crate) fn is_failure(self) -> bool {
        matches!(self, Self::Code(c) if c != 0) || matches!(self, Self::Signal(_))
    }
}

impl From<egui_term::PtyExitStatus> for ExitStatus {
    fn from(status: egui_term::PtyExitStatus) -> Self {
        match status {
            egui_term::PtyExitStatus::Code(code) => Self::Code(code),
            egui_term::PtyExitStatus::Signal(signal) => Self::Signal(signal),
            egui_term::PtyExitStatus::Unknown => Self::Unknown,
        }
    }
}

/// What the host observes a terminal doing. A shell at its prompt is neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Activity {
    /// A command other than the shell is running.
    Running,
    /// The shell ended and the pane is still open.
    Exited,
}

pub(crate) struct Pane {
    _process_group: super::process_cleanup::PaneProcessGroup,
    /// Matches the key of the window's pane map.
    pub(crate) id: PaneId,
    pub(crate) backend: TerminalBackend,
    pub(crate) exited: bool,
    /// Recorded in `drain_pty_events`, so a crash can be told from a clean exit.
    pub(crate) exit_status: Option<ExitStatus>,
    pub(crate) name: Option<String>,
    /// Title shown before the user or the shell names the pane.
    pub(crate) placeholder_title: Option<String>,
    /// The user named this pane, so terminal title sequences leave it alone.
    pub(crate) name_locked: bool,
    pub(crate) font_size: f32,
    /// The pane closes by itself when its process exits cleanly.
    pub(crate) ephemeral: bool,
    pub(crate) initial_cwd: Option<PathBuf>,
    reported_cwd: super::reported_cwd::ReportedCwd,
    /// The raw OSC 2 title, tracked even when it does not name the pane.
    pub(crate) pty_title: Option<String>,
    /// Polled once a second by `tick_terminal_activity`.
    pub(crate) activity: Option<Activity>,
    pub(crate) last_pty_output_at: Option<std::time::Instant>,
}

/// Why a terminal did not start, naming what was asked for.
#[derive(Debug, Clone)]
pub(crate) struct TerminalSpawnError {
    pane_id: PaneId,
    program: String,
    working_directory: Option<PathBuf>,
    cause: String,
}

impl std::fmt::Display for TerminalSpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "terminal pane {} could not start {:?} in {}: {}",
            self.pane_id,
            self.program,
            self.working_directory
                .as_deref()
                .map_or_else(|| "the default directory".into(), |dir| dir.display().to_string()),
            self.cause
        )
    }
}

impl std::error::Error for TerminalSpawnError {}

impl Pane {
    /// Start a terminal. `PlexiApp::construct_terminal` is the only production
    /// caller.
    pub(crate) fn start(
        id: PaneId,
        ctx: egui::Context,
        tx: Sender<(u64, PtyEvent)>,
        mut settings: BackendSettings,
        font_size: f32,
        ephemeral: bool,
        placeholder_title: Option<String>,
    ) -> Result<Self, TerminalSpawnError> {
        settings.env.insert(
            super::process_cleanup::SESSION_ENV.into(),
            super::process_cleanup::session_marker().into(),
        );
        let initial_cwd = settings.working_directory.clone();
        let program = settings.shell.clone();
        let reported_cwd = super::reported_cwd::ReportedCwd::default();
        if cfg!(windows) {
            settings.byte_tap = Some(reported_cwd.tap());
        }
        let backend = TerminalBackend::new(id, ctx, tx, settings).map_err(|cause| {
            let error = TerminalSpawnError {
                pane_id: id,
                program,
                working_directory: initial_cwd.clone(),
                cause: cause.to_string(),
            };
            log::error!("{error}");
            error
        })?;
        log::info!("terminal_pane: pane_id={id} shell pid={}", backend.child_pid());
        Ok(Self {
            _process_group: super::process_cleanup::PaneProcessGroup::record(backend.child_pid()),
            id,
            backend,
            exited: false,
            exit_status: None,
            name: None,
            placeholder_title,
            name_locked: false,
            font_size,
            ephemeral,
            initial_cwd,
            reported_cwd,
            pty_title: None,
            activity: None,
            last_pty_output_at: None,
        })
    }

    /// A terminal running exactly `settings`, for a test.
    #[cfg(test)]
    pub(crate) fn fixture(
        id: PaneId,
        ctx: egui::Context,
        tx: Sender<(u64, PtyEvent)>,
        settings: BackendSettings,
        font_size: f32,
    ) -> Result<Self, TerminalSpawnError> {
        Self::start(id, ctx, tx, settings, font_size, false, None)
    }

    /// The name on the pane's header: the user's or the shell's, else the
    /// placeholder from its context.
    pub(crate) fn display_name(&self) -> Option<&str> {
        self.name.as_deref().or(self.placeholder_title.as_deref())
    }

    /// The directory the pane is in now, else the one it started in.
    pub(crate) fn cwd(&self) -> Option<PathBuf> {
        super::shell::get_pid_cwd(self.backend.child_pid())
            .or_else(|| self.reported_cwd.get())
            .or_else(|| self.initial_cwd.clone())
    }

    /// The directory the shell is in right now, read afresh; none once it ends.
    pub(crate) fn current_cwd(&self) -> Option<PathBuf> {
        super::shell::get_pid_cwd_fresh(self.backend.child_pid())
            .or_else(|| self.reported_cwd.get())
    }

    /// Send bytes to the terminal as if typed.
    pub(crate) fn write(&mut self, bytes: Vec<u8>) {
        self.backend
            .process_command(egui_term::BackendCommand::Write(bytes));
    }

    /// True when the shell sits at its prompt: not exited, nothing running.
    pub(crate) fn is_idle_shell(&self) -> bool {
        if self.exited || self.activity.is_some() {
            return false;
        }
        let shell = self.backend.child_pid();
        !self
            .backend
            .foreground_pid()
            .is_some_and(|fg| fg > 0 && fg != shell as i32)
    }

    /// True when the process ended with an error and the pane is still open.
    pub(crate) fn failed(&self) -> bool {
        self.exited && self.exit_status.is_some_and(ExitStatus::is_failure)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Stint 1499: a terminal that cannot start says why, naming the program
    /// and the original cause, instead of returning a bare None.
    #[test]
    fn terminal_spawn_failure_names_the_program_and_the_cause() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let error = match Pane::start(
            7,
            egui::Context::default(),
            tx,
            BackendSettings {
                shell: "/nonexistent/plexi-test-shell".into(),
                ..Default::default()
            },
            14.0,
            false,
            None,
        ) {
            Ok(_) => panic!("a missing shell must not start a terminal"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("/nonexistent/plexi-test-shell"), "{error}");
        assert!(
            error.to_lowercase().contains("no such file"),
            "names the original cause: {error}"
        );
    }
}
