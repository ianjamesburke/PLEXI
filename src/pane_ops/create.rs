//! Terminal construction and placement. Every terminal is built by
//! [`PlexiApp::construct_terminal`] from a [`TerminalLaunch`]; placement
//! receives a finished pane and never chooses a directory or a command.

use crate::app::PlexiApp;
use crate::host::pane::{Pane, TerminalSpawnError};
use crate::host::shell;
use egui_tiles::{TileId};
use plexi_host_model::model::PaneId;
use std::path::{Path, PathBuf};

/// Context identity stamped into a new pane's `PLEXI_CONTEXT_*` environment.
///
/// Carried explicitly so a pane can be created for a context that is not the
/// active one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaneContextEnv {
    pub(crate) context_id: u64,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) root: Option<PathBuf>,
}

/// The command a terminal starts with instead of an interactive shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaunchCommand {
    pub(crate) command: String,
    pub(crate) close_on_exit: bool,
}

/// Everything a terminal is constructed from, decided before construction.
#[derive(Clone, Debug)]
pub(crate) struct TerminalLaunch {
    pub(crate) pane_id: PaneId,
    pub(crate) context: PaneContextEnv,
    /// Exactly the directory the shell starts in; `None` is the backend
    /// default.
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) command: Option<LaunchCommand>,
    /// The pane closes when its shell exits, with or without a command.
    pub(crate) ephemeral: bool,
}

/// Where a split lands: beside `target_tile` in window `win_idx`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SplitPlacement {
    pub(crate) win_idx: usize,
    pub(crate) target_tile: TileId,
    pub(crate) vertical: bool,
    pub(crate) new_pane_first: bool,
    pub(crate) keep_focus: bool,
}

/// Placeholder header title for a new terminal, from its context and cwd.
pub(crate) fn derive_context_placeholder_title(
    context_name: &str,
    cwd: Option<&Path>,
    context_root: Option<&Path>,
) -> String {
    let name = context_name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    cwd.or(context_root)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Terminal")
        .to_string()
}

impl PlexiApp {
    /// The identity for a pane owned by `win_idx`. The caller names the target
    /// window, since a command can create panes outside the visible context.
    pub(crate) fn pane_context_env_for_window(&self, win_idx: usize) -> PaneContextEnv {
        self.pane_context_env_for_context(self.windows[win_idx].context_id)
    }

    pub(crate) fn pane_context_env_for_context(&self, context_id: u64) -> PaneContextEnv {
        PaneContextEnv {
            context_id,
            name: self.context_name_for(context_id),
            description: self.context_description_for(context_id),
            root: self.context_root_for(context_id),
        }
    }

    /// A terminal launch into `context` with a newly reserved pane id.
    pub(crate) fn terminal_launch(
        &mut self,
        context: PaneContextEnv,
        cwd: Option<PathBuf>,
        command: Option<LaunchCommand>,
    ) -> TerminalLaunch {
        TerminalLaunch {
            pane_id: self.host.alloc_pane_id(),
            context,
            cwd,
            ephemeral: command.as_ref().is_some_and(|c| c.close_on_exit),
            command,
        }
    }

    /// Construct one terminal. It is not installed anywhere; dropping it on a
    /// failed placement ends its shell.
    pub(crate) fn construct_terminal(
        &self,
        launch: TerminalLaunch,
    ) -> Result<Pane, TerminalSpawnError> {
        Self::construct_terminal_in(
            &self.ctx,
            &self.pty_event_tx,
            &self.colors,
            self.default_font_size,
            launch,
        )
    }

    /// [`Self::construct_terminal`] for a caller that has no `PlexiApp` yet
    /// (workspace restore).
    pub(crate) fn construct_terminal_in(
        ctx: &egui::Context,
        pty_event_tx: &std::sync::mpsc::Sender<(u64, egui_term::PtyEvent)>,
        colors: &crate::ui::theme::Colors,
        default_font_size: f32,
        launch: TerminalLaunch,
    ) -> Result<Pane, TerminalSpawnError> {
        let TerminalLaunch {
            pane_id,
            context,
            cwd,
            command,
            ephemeral,
        } = launch;
        log::info!(
            "construct_terminal: pane_id={pane_id} context_id={} cwd={cwd:?}",
            context.context_id,
        );
        let placeholder =
            derive_context_placeholder_title(&context.name, cwd.as_deref(), context.root.as_deref());
        let mut env = shell::build_env();
        env.insert("PLEXI_PANE_ID".into(), pane_id.to_string());
        env.insert("PLEXI_SOCKET".into(), crate::platform::ipc::endpoint());
        env.insert("PLEXI_CONTEXT_ID".into(), context.context_id.to_string());
        env.insert("PLEXI_CONTEXT_NAME".into(), context.name);
        env.insert("PLEXI_CONTEXT_DESCRIPTION".into(), context.description);
        if let Some(root) = &context.root {
            env.insert(
                "PLEXI_CONTEXT_ROOT".into(),
                root.to_string_lossy().into_owned(),
            );
        }
        let shell_path = shell::detect_shell();
        let args = shell::default_shell_args(&shell_path);
        let mut settings = egui_term::BackendSettings {
            shell: shell_path,
            args,
            env,
            dynamic_colors: crate::ui::theme::terminal_dynamic_colors(colors),
            working_directory: cwd,
            byte_tap: None,
        };
        if let Some(command) = &command {
            super::apply_initial_cmd(&mut settings, &command.command, command.close_on_exit);
        }
        Pane::start(
            pane_id,
            ctx.clone(),
            pty_event_tx.clone(),
            settings,
            default_font_size,
            ephemeral,
            Some(placeholder),
        )
    }


    /// Install a constructed terminal beside `at.target_tile` in `at.win_idx`.
    /// Reads and writes no `active_window`; `keep_focus` leaves the window's
    /// focus alone. Returns the installed pane's id.
    pub(crate) fn install_split(
        &mut self,
        at: SplitPlacement,
        pane: Pane,
    ) -> Result<PaneId, String> {
        let SplitPlacement {
            win_idx,
            target_tile,
            vertical,
            new_pane_first,
            keep_focus,
        } = at;
        let new_id = pane.id;
        log::info!(
            "install_split: win_idx={win_idx} target_tile={target_tile:?} pane_id={new_id} \
             vertical={vertical} keep_focus={keep_focus}"
        );
        self.windows[win_idx]
            .panes
            .insert(new_id, pane)
            .map_err(|_| format!("pane id {new_id} is already installed"))?;
        let new_tile = super::layout::insert_split_tile(
            &mut self.windows[win_idx].tree,
            Some(target_tile),
            new_id,
            vertical,
            new_pane_first,
        );
        if !keep_focus {
            self.set_window_focused_pane(win_idx, new_tile);
        }
        // Saved settled like every other split caller (stints 1440, 1511).
        self.windows[win_idx].simplify_and_reconcile();
        Ok(new_id)
    }
}
