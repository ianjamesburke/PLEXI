//! Bringing a saved workspace back: same contexts, windows and splits, with a
//! new shell in each pane's directory.

use crate::config;
use crate::host::context::{Context, Window};
use crate::host::pane::Pane;
use crate::pane_ops::create::{PaneContextEnv, TerminalLaunch};
use crate::workspace::router::WorkspaceRouter;
use crate::workspace::{SavedPaneKind, WorkspaceFile};
use plexi_host_model::model::PaneId;
use std::collections::HashMap;

pub(crate) struct RestoredWorkspace {
    pub(crate) router: WorkspaceRouter,
    pub(crate) windows: Vec<Window>,
    pub(crate) active_window: usize,
    pub(crate) sidebar_visible: bool,
    pub(crate) context_active_window: HashMap<u64, u64>,
    pub(crate) next_pane_id: PaneId,
    pub(crate) next_window_id: u64,
}

/// Starts the terminal for one launch. Restore takes it as a function so a
/// test can make one pane fail.
pub(crate) type StartTerminal<'a> =
    &'a dyn Fn(TerminalLaunch) -> Result<Pane, crate::host::pane::TerminalSpawnError>;

/// Rebuild `saved`. `None` when it holds no context or no window.
///
/// A pane whose shell does not start is an error for the whole restore: the
/// session would otherwise save a layout without it.
pub(crate) fn restore(
    saved: WorkspaceFile,
    start: StartTerminal<'_>,
) -> Result<Option<RestoredWorkspace>, String> {
    if saved.contexts.is_empty() || saved.windows.is_empty() {
        return Ok(None);
    }
    let active_context = saved.active_context.min(saved.contexts.len() - 1);
    let contexts: Vec<Context> = saved.contexts;
    let mut next_window_id = 1 + saved.windows.iter().map(|w| w.window_id).max().unwrap_or(0);
    let mut windows = Vec::with_capacity(saved.windows.len());
    for saved_window in saved.windows {
        let context = contexts
            .iter()
            .find(|context| context.context_id == saved_window.context_id);
        let mut tree = saved_window.tree;
        let mut panes = HashMap::new();
        for saved_pane in saved_window.panes {
            if matches!(saved_pane.kind, SavedPaneKind::Portal { .. }) {
                // The context it showed is restored in its own right.
                if let Some(tile) = tree.tiles.find_pane(&saved_pane.id) {
                    tree.remove_recursively(tile);
                }
                continue;
            }
            let cwd = [&saved_pane.cwd, &saved_window.path]
                .into_iter()
                .find(|dir| dir.is_dir())
                .cloned()
                .or_else(dirs::home_dir);
            if cwd.as_ref() != Some(&saved_pane.cwd) {
                log::warn!(
                    "workspace_restore: pane {} directory {} is gone; starting in {cwd:?}",
                    saved_pane.id,
                    saved_pane.cwd.display()
                );
            }
            let mut pane = start(TerminalLaunch {
                pane_id: saved_pane.id,
                context: PaneContextEnv {
                    context_id: saved_window.context_id,
                    name: context.map(|c| c.name.to_string()).unwrap_or_default(),
                    description: context
                        .and_then(|c| c.description.clone())
                        .unwrap_or_default(),
                    root: context.map(|c| c.root.clone()),
                },
                cwd,
                command: None,
                ephemeral: false,
            })
            .map_err(|error| error.to_string())?;
            pane.name = saved_pane.name;
            pane.name_locked = saved_pane.name_locked && pane.name.is_some();
            panes.insert(saved_pane.id, pane);
        }
        let mut window = Window {
            name: if is_auto_window_name(&saved_window.name) {
                String::new()
            } else {
                saved_window.name
            },
            path: saved_window.path,
            tree,
            panes: panes.into(),
            focused_pane: saved_window.focused_pane,
            zoomed_pane: None,
            grid_x: saved_window.grid_x,
            grid_y: saved_window.grid_y,
            // Old files have no window ids.
            window_id: if saved_window.window_id == 0 {
                next_window_id += 1;
                next_window_id - 1
            } else {
                saved_window.window_id
            },
            context_id: saved_window.context_id,
        };
        if window.panes.is_empty() {
            window.tree = egui_tiles::Tree::empty("plexi");
            window.focused_pane = None;
        } else {
            window.reconcile_stale_tiles();
            if window
                .focused_pane
                .is_none_or(|tile| window.tree.tiles.get(tile).is_none())
            {
                window.focused_pane = window
                    .tree
                    .root
                    .and_then(|root| window.find_first_pane_in(root));
            }
        }
        windows.push(window);
    }
    let active_context_id = contexts[active_context].context_id;
    let active_window = saved
        .context_active_window
        .get(&active_context_id)
        .and_then(|id| windows.iter().position(|w| w.window_id == *id))
        .or_else(|| windows.iter().position(|w| w.context_id == active_context_id))
        .unwrap_or(0);
    log::info!(
        "workspace_restore: restored contexts={} windows={} active_window={active_window}",
        contexts.len(),
        windows.len(),
    );
    Ok(Some(RestoredWorkspace {
        router: WorkspaceRouter::new(contexts, active_context),
        windows,
        active_window,
        sidebar_visible: saved.sidebar_visible,
        context_active_window: saved.context_active_window,
        next_pane_id: saved.next_pane_id,
        next_window_id,
    }))
}

/// Names Plexi once gave windows by itself, like `Page 1,0`. Dropped on load,
/// so they do not look like names a person chose.
fn is_auto_window_name(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("Page ") {
        let mut parts = rest.splitn(2, ',');
        let x = parts.next().unwrap_or("");
        let y = parts.next().unwrap_or("");
        if !x.is_empty()
            && x.chars().all(|c| c.is_ascii_digit())
            && !y.is_empty()
            && y.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    if let Some(rest) = name.strip_prefix("Context ") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

impl super::PlexiApp {
    /// Load the saved workspace into this new app. `false` when there is
    /// none, or when it could not be restored; then the saved file is left
    /// alone and this session does not save over it.
    pub(crate) fn restore_saved_workspace(&mut self) -> bool {
        let loaded = match WorkspaceFile::load() {
            Ok(saved) => saved,
            Err(error) => {
                self.workspace_load_failure = error.save_block().is_some().then_some(error);
                return false;
            }
        };
        match restore(loaded, &|launch| self.construct_terminal(launch)) {
            Ok(Some(restored)) => {
                self.install_restored_workspace(restored);
                true
            }
            Ok(None) => false,
            Err(reason) => {
                self.workspace_load_failure =
                    Some(crate::workspace::WorkspaceLoadError::not_started(
                        &config::config_dir(),
                        reason,
                    ));
                false
            }
        }
    }

    pub(crate) fn install_restored_workspace(&mut self, restored: RestoredWorkspace) {
        self.router = restored.router;
        self.windows = restored.windows;
        self.active_window = restored.active_window;
        self.sidebar_visible = restored.sidebar_visible;
        self.context_active_window = restored.context_active_window;
        self.next_window_id = restored.next_window_id;
        self.host.seed_next_pane_id(restored.next_pane_id);
    }
}
