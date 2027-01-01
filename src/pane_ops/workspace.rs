//! Contexts, pages and the saved workspace: create, switch, park, delete, save.

use crate::app::PlexiApp;
use crate::host::context::{ContextName, Window};
use crate::host::pane::Pane;
use crate::workspace::WorkspaceFile;
use plexi_host_model::model::PaneId;
use std::path::{Path, PathBuf};

/// End the shells of removed windows off the UI thread: each waits for its
/// process to go.
fn dispose_removed_windows(windows: Vec<Window>, what: &'static str) {
    log::info!("{what}: disposing {} window(s)", windows.len());
    std::thread::spawn(move || drop(windows));
}

impl PlexiApp {
    pub(crate) fn auto_context_name_for_path(
        &self,
        context_id: u64,
        path: &std::path::Path,
    ) -> String {
        let base = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("Context {}", self.router.len() + 1));
        let existing = self
            .router
            .iter()
            .find(|context| context.context_id != context_id && context.name.displayed() == base);
        let Some(existing) = existing else {
            return base;
        };

        let mut suffix = 2;
        loop {
            let candidate = format!("{base} ({suffix})");
            if !self.router.iter().any(|context| {
                context.context_id != context_id && context.name.displayed() == candidate
            }) {
                log::info!(
                    "context_auto_name: '{}' collides with context {} — using '{}'",
                    base,
                    existing.context_id,
                    candidate
                );
                return candidate;
            }
            suffix += 1;
        }
    }

    /// Resolve an empty auto name from a focused terminal exactly once. A
    /// terminal may not have reported its cwd on the creation frame, so this
    /// runs from the host logic loop until that first report arrives.
    pub(crate) fn resolve_auto_context_names(&mut self) {
        let unresolved: Vec<(usize, u64)> = self
            .router
            .iter()
            .enumerate()
            .filter(|(_, context)| context.name.is_unresolved_auto())
            .map(|(idx, context)| (idx, context.context_id))
            .collect();
        for (idx, context_id) in unresolved {
            let cwd = self
                .windows
                .iter()
                .find(|window| window.context_id == context_id)
                .and_then(|window| {
                    window
                        .focused_pane
                        .and_then(|tile_id| window.get_focused_pane_cwd(tile_id))
                });
            let Some(cwd) = cwd else {
                continue;
            };
            let name = self.auto_context_name_for_path(context_id, &cwd);
            self.router.get_mut(idx).name = ContextName::auto(name.clone());
            log::info!(
                "context_auto_name: context_id={context_id} cwd={} name={name}",
                cwd.display()
            );
            self.mark_workspace_dirty();
        }
    }

    /// Apply a rename submission. Blank submissions intentionally return the
    /// label to automatic mode, using the focused cwd (or the context root if
    /// that terminal is between cwd reports).
    pub(crate) fn rename_context(&mut self, ctx_idx: usize, submitted: &str) -> String {
        let context_id = self.router.get(ctx_idx).context_id;
        let trimmed = submitted.trim();
        let name = if trimmed.is_empty() {
            let cwd = self
                .windows
                .iter()
                .find(|window| window.context_id == context_id)
                .and_then(|window| {
                    window
                        .focused_pane
                        .and_then(|tile_id| window.get_focused_pane_cwd(tile_id))
                        .or_else(|| Some(window.path.clone()))
                });
            match cwd {
                Some(cwd) => ContextName::auto(self.auto_context_name_for_path(context_id, &cwd)),
                None => ContextName::auto(String::new()),
            }
        } else {
            ContextName::custom(trimmed)
        };
        let displayed = name.displayed().to_owned();
        self.router.get_mut(ctx_idx).name = name;
        log::info!("context_rename: context_id={context_id} name={displayed}");
        self.mark_workspace_dirty();
        displayed
    }

    /// Open a context at the home directory. It is named after the directory
    /// its shell reports.
    pub(crate) fn new_context(&mut self) {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        self.create_context(home, ContextName::auto(String::new()));
    }

    /// Open a context anchored at `path`, named after it.
    pub(crate) fn new_context_at_path(&mut self, path: PathBuf) {
        let name = self.auto_context_name_for_path(0, &path);
        self.create_context(path, ContextName::auto(name));
    }

    /// Create a context with one terminal in it and switch to it. Nothing
    /// changes when the terminal does not start.
    fn create_context(&mut self, root: PathBuf, name: ContextName) {
        let context_id = self.next_window_id;
        let window_id = context_id + 1;
        let launch = self.terminal_launch(
            super::create::PaneContextEnv {
                context_id,
                name: name.displayed().to_owned(),
                description: String::new(),
                root: Some(root.clone()),
            },
            Some(root.clone()),
            None,
        );
        let pane = match self.construct_terminal(launch) {
            Ok(pane) => pane,
            Err(error) => {
                log::error!("create_context: {error}");
                self.notice(&error.to_string());
                return;
            }
        };
        self.next_window_id += 2;
        if let Some(old) = self.active_focused_pane_id() {
            let old_context = self.router.active().context_id;
            self.context_last_pane.insert(old_context, old);
        }
        self.windows.push(Window {
            name: String::new(),
            path: root.clone(),
            tree: egui_tiles::Tree::empty("plexi"),
            panes: Default::default(),
            focused_pane: None,
            zoomed_pane: None,
            grid_x: 0,
            grid_y: 0,
            window_id,
            context_id,
        });
        let win_idx = self.windows.len() - 1;
        self.install_window_root(win_idx, pane);
        self.router.push(crate::host::context::Context {
            name,
            root,
            description: None,
            context_id,
            parked: false,
        });
        self.router.activate_last();
        self.active_window = win_idx;
        self.context_active_window.insert(context_id, window_id);
        self.record_focused_pane_memory();
        self.mark_workspace_dirty();
        log::info!("context: created {context_id}");
    }

    /// The first free column to the right of `context_id`'s pages on `grid_y`.
    pub(crate) fn next_page_x(&self, context_id: u64, grid_y: u32) -> u32 {
        self.windows
            .iter()
            .filter(|w| w.context_id == context_id && w.grid_y == grid_y)
            .map(|w| w.grid_x + 1)
            .max()
            .unwrap_or(0)
    }

    /// Open a terminal page to the right of the active one and switch to it.
    pub(crate) fn new_page_right(&mut self) {
        let context_id = self.router.active().context_id;
        let grid_y = self.windows[self.active_window].grid_y;
        let grid_x = self.next_page_x(context_id, grid_y);
        let context = self.pane_context_env_for_context(context_id);
        let cwd = self.default_page_cwd();
        let launch = self.terminal_launch(context, Some(cwd), None);
        self.create_page_at(grid_x, grid_y, context_id, launch);
    }

    /// The directory a user-opened page starts in: the active context's
    /// root, or home in place of `/`. Decided by the caller as admission;
    /// [`Self::create_page_at`] takes the launch's directory as given.
    pub(crate) fn default_page_cwd(&self) -> PathBuf {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        self.resolve_new_pane_cwd(None)
            .filter(|p| p != &PathBuf::from("/"))
            .unwrap_or(home)
    }

    /// Shared creation helper: construct `launch` into a single-pane window at
    /// `(grid_x, grid_y)` in `context_id` and make it the active window. The
    /// launch's directory is used as given.
    pub(crate) fn create_page_at(
        &mut self,
        grid_x: u32,
        grid_y: u32,
        context_id: u64,
        launch: super::create::TerminalLaunch,
    ) -> Option<PaneId> {
        let pane_id = launch.pane_id;
        let pane = match self.construct_terminal(launch) {
            Ok(pane) => pane,
            Err(error) => {
                log::error!("create_page_at({grid_x},{grid_y}): pane {pane_id}: {error}");
                return None;
            }
        };
        Some(self.install_new_window(grid_x, grid_y, context_id, pane))
    }

    /// Install a constructed terminal as the only pane of a new window at
    /// `(grid_x, grid_y)` in `context_id` and make it the active window. The
    /// window's path is the pane's directory (home for a backend default).
    pub(crate) fn install_new_window(
        &mut self,
        grid_x: u32,
        grid_y: u32,
        context_id: u64,
        pane: Pane,
    ) -> PaneId {
        let pane_id = pane.id;
        let path = pane
            .initial_cwd
            .clone()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        log::info!(
            "install_new_window({grid_x},{grid_y}): pane_id={pane_id} cwd={} context_id={context_id}",
            path.display()
        );
        let old_window_id = self.windows[self.active_window].window_id;
        let old_focus = self.windows[self.active_window].focused_pane;
        let mut tiles = egui_tiles::Tiles::default();
        let root_tile = tiles.insert_pane(pane_id);
        let panes: crate::host::context::PaneMap = [(pane_id, pane)].into_iter().collect();
        let win_id = self.next_window_id;
        self.next_window_id += 1;
        self.push_focus_history(old_window_id, old_focus);
        self.windows.push(Window {
            name: String::new(),
            path,
            tree: egui_tiles::Tree::new("plexi", root_tile, tiles),
            panes,
            focused_pane: Some(root_tile),
            zoomed_pane: None,
            grid_x,
            grid_y,
            window_id: win_id,
            context_id,
        });
        self.active_window = self.windows.len() - 1;
        self.context_active_window.insert(context_id, win_id);
        log::info!("window: created window={win_id} context={context_id}");
        pane_id
    }

    /// Construct `launch` and make it window `win_idx`'s only pane. `None`
    /// when the terminal does not start.
    pub(crate) fn seed_window_root_pane(
        &mut self,
        win_idx: usize,
        launch: super::create::TerminalLaunch,
    ) -> Option<(PaneId, egui_tiles::TileId)> {
        let pane_id = launch.pane_id;
        match self.construct_terminal(launch) {
            Ok(pane) => Some((pane_id, self.install_window_root(win_idx, pane))),
            Err(error) => {
                log::error!("seed_window_root_pane: {error}");
                self.notice(&error.to_string());
                None
            }
        }
    }

    /// Install a constructed terminal as window `win_idx`'s whole tree,
    /// replacing what was there.
    pub(crate) fn install_window_root(
        &mut self,
        win_idx: usize,
        pane: Pane,
    ) -> egui_tiles::TileId {
        let mut tiles = egui_tiles::Tiles::default();
        let root_tile = tiles.insert_pane(pane.id);
        let win = &mut self.windows[win_idx];
        win.tree = egui_tiles::Tree::new("plexi", root_tile, tiles);
        win.panes = [(pane.id, pane)].into_iter().collect();
        win.focused_pane = Some(root_tile);
        win.zoomed_pane = None;
        root_tile
    }

    /// Replace everything in the active window with one new terminal.
    pub(crate) fn reset_active_context(&mut self) {
        let cwd = self.cwd_for_welcome_tab();
        let context = self.pane_context_env_for_window(self.active_window);
        let launch = self.terminal_launch(context, Some(cwd), None);
        self.seed_window_root_pane(self.active_window, launch);
        self.mark_workspace_dirty();
    }

    pub(crate) fn delete_context(&mut self, ws_index: usize) {
        self.cancel_context_rename("context removal");
        if self.router.len() <= 1 {
            return;
        }
        let context_id = self.router.get(ws_index).context_id;
        let (doomed, kept) = std::mem::take(&mut self.windows)
            .into_iter()
            .partition(|w| w.context_id == context_id);
        self.windows = kept;
        dispose_removed_windows(doomed, "delete_context");
        self.router.remove_at(ws_index);
        self.context_active_window.remove(&context_id);
        self.context_last_pane.remove(&context_id);
        log::info!("delete_context: removed {context_id}");
        self.pick_active_context_from_workspace();
        self.mark_workspace_dirty();
    }

    pub(crate) fn delete_window(&mut self, index: usize) {
        if self.windows.len() <= 1 {
            return;
        }
        let removed_ws_id = self.windows[index].context_id;
        let removed_win_id = self.windows[index].window_id;
        let was_active = self.active_window == index;
        let removed_x = self.windows[index].grid_x;
        let removed_y = self.windows[index].grid_y;
        let removed_window = self.windows.remove(index);
        log::info!("delete_window: removed window_id={removed_win_id} ctx_id={removed_ws_id}");
        dispose_removed_windows(vec![removed_window], "delete_window");

        // If the deleted window was the stored last-visited for its context,
        // point to another window in the same context so the palette doesn't
        // navigate to a ghost window_id.
        if self.context_active_window.get(&removed_ws_id) == Some(&removed_win_id) {
            if let Some(replacement) = self.windows.iter().find(|w| w.context_id == removed_ws_id) {
                self.context_active_window
                    .insert(removed_ws_id, replacement.window_id);
            } else {
                self.context_active_window.remove(&removed_ws_id);
            }
        }

        // If context now has no windows, remove it too.
        let ws_has_windows = self.windows.iter().any(|c| c.context_id == removed_ws_id);
        if !ws_has_windows {
            if let Some(ws_idx) = self.router.position(|w| w.context_id == removed_ws_id) {
                self.router.remove_at(ws_idx);
            }
        }

        if was_active {
            self.active_window = self.nearest_context_after_delete(removed_x, removed_y);
            // Sync router active to the new active window's context.
            let new_ctx_id = self.windows[self.active_window].context_id;
            if let Some(ctx_idx) = self.router.position(|w| w.context_id == new_ctx_id) {
                self.router.set_active(ctx_idx);
                self.context_active_window
                    .insert(new_ctx_id, self.windows[self.active_window].window_id);
            }
        } else if self.active_window >= self.windows.len() {
            self.active_window = self.windows.len() - 1;
        } else if self.active_window > index {
            self.active_window -= 1;
        }

        self.sync_dialog_focus();

        // ── Compact the grid: shift columns left if a column becomes empty ──
        self.compact_workspace_grid(removed_ws_id);
    }

    /// After a deletion, compact each row independently: within each row,
    /// shift windows left to close any gaps in grid_x. This ensures that
    /// deleting the left-most window in a row causes the rest to slide over.
    fn compact_workspace_grid(&mut self, ctx_id: u64) {
        // Collect positions: (window_id, grid_y, grid_x) for windows in the given context.
        let entries: Vec<(u64, u32, u32)> = self
            .windows
            .iter()
            .filter(|w| w.context_id == ctx_id)
            .map(|w| (w.window_id, w.grid_y, w.grid_x))
            .collect();

        // Group by row (grid_y)
        let mut by_row: std::collections::HashMap<u32, Vec<(u64, u32)>> =
            std::collections::HashMap::new();
        for (win_id, y, x) in entries {
            by_row.entry(y).or_default().push((win_id, x));
        }

        // For each row, sort by x and assign sequential new_x = 0,1,2,...
        let mut updates: Vec<(u64, u32)> = Vec::new();
        for (_, mut items) in by_row {
            items.sort_by_key(|(_, x)| *x);
            for (new_x, (win_id, _)) in items.iter().enumerate() {
                updates.push((*win_id, new_x as u32));
            }
        }

        // Apply updates
        let mut old_to_new: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
        for win in self.windows.iter_mut() {
            if let Some(&(_, new_x)) = updates.iter().find(|(id, _)| *id == win.window_id) {
                if win.grid_x != new_x {
                    old_to_new.insert(win.grid_x, new_x);
                    win.grid_x = new_x;
                }
            }
        }

        // Update last_page_x_per_row bookkeeping for any shifted columns
        for last_x in self.last_page_x_per_row.values_mut() {
            if let Some(&new) = old_to_new.get(last_x) {
                *last_x = new;
            }
        }
    }

    /// Switch the active context to `new_ctx_idx` and restore its last focused pane.
    pub(crate) fn switch_workspace(&mut self, new_ctx_idx: usize) {
        if new_ctx_idx != self.router.active_idx() {
            self.cancel_context_rename("context switch");
        }
        // Record the outgoing focus so Cmd+[ can return here from any context.
        if let Some(w) = self.windows.get(self.active_window) {
            let old_window_id = w.window_id;
            let old_focus = w.focused_pane;
            self.push_focus_history(old_window_id, old_focus);
        }

        // Save the current context's active window and last focused pane.
        let old_ctx_id = self.router.active().context_id;
        if let Some(old_pane_id) = self.active_focused_pane_id() {
            self.context_last_pane.insert(old_ctx_id, old_pane_id);
        }
        self.context_active_window
            .insert(old_ctx_id, self.windows[self.active_window].window_id);

        self.router.set_active(new_ctx_idx);
        self.pick_active_context_from_workspace();

        // Restore the new context's last focused pane.
        let new_ctx_id = self.router.active().context_id;
        let remembered = self
            .context_last_pane
            .get(&new_ctx_id)
            .and_then(|pane| self.find_pane_in_any_window(*pane))
            .filter(|(win_idx, _)| self.windows[*win_idx].context_id == new_ctx_id);
        if let Some((win_idx, tile_id)) = remembered {
            self.active_window = win_idx;
            self.windows[win_idx].navigate_to(tile_id);
        } else if let Some(win) = self.windows.get_mut(self.active_window) {
            if let Some(first_tile) = win.tree.root.and_then(|r| win.find_first_pane_in(r)) {
                win.navigate_to(first_tile);
            }
        }
        self.record_focused_pane_memory();
    }

    pub(crate) fn pick_active_context_from_workspace(&mut self) {
        let ctx_id = self.router.active().context_id;
        let preferred = self.context_active_window.get(&ctx_id).copied();
        if let Some(win_id) = preferred {
            if let Some(idx) = self
                .windows
                .iter()
                .position(|w| w.window_id == win_id && w.context_id == ctx_id)
            {
                self.active_window = idx;
                self.record_context_visit(win_id);
                return;
            }
        }
        if let Some(idx) = self.windows.iter().position(|w| w.context_id == ctx_id) {
            self.active_window = idx;
            let wid = self.windows[idx].window_id;
            self.context_active_window.insert(ctx_id, wid);
            self.record_context_visit(wid);
        }
    }

    /// Toggle parked state on the active context. When parking, focus moves
    /// to the nearest unparked neighbor. When unparking (called from sidebar
    /// click), the context is restored and focused.
    pub(crate) fn toggle_park_active_context(&mut self) {
        let idx = self.router.active_idx();
        if self.router.get(idx).parked {
            self.unpark_context(idx);
        } else {
            self.park_context(idx);
        }
    }

    /// Park a specific context by index, moving focus to the nearest unparked neighbor.
    pub(crate) fn park_context(&mut self, idx: usize) {
        self.cancel_context_rename("context parked");
        if self.router.get(idx).parked {
            return;
        }
        let name = self.router.get(idx).name.clone();
        self.router.get_mut(idx).parked = true;
        log::info!("context: parked '{name}' (idx={idx})");

        if self.router.active_idx() == idx {
            let len = self.router.len();
            let next_unparked = (1..len)
                .map(|offset| (idx + offset) % len)
                .find(|&i| !self.router.get(i).parked);
            if let Some(new_idx) = next_unparked {
                self.switch_workspace(new_idx);
            }
        }
        self.mark_workspace_dirty();
    }

    /// Unpark a specific context by index and switch focus to it.
    pub(crate) fn unpark_context(&mut self, idx: usize) {
        self.cancel_context_rename("context unparked");
        self.router.get_mut(idx).parked = false;
        log::info!(
            "context: unparked '{}' (idx={idx})",
            self.router.get(idx).name
        );
        self.switch_workspace(idx);
        self.mark_workspace_dirty();
    }

    /// An omitted target uses the active context; an unknown explicit target fails closed.
    pub(crate) fn resolve_context_idx(
        &self,
        context_id: Option<u64>,
        op: &str,
    ) -> Result<usize, String> {
        match context_id {
            Some(cid) => self
                .router
                .position(|c| c.context_id == cid)
                .ok_or_else(|| {
                    let error = format!("context {cid} not found");
                    log::info!("{op}: rejected: {error}");
                    error
                }),
            None => Ok(self.router.active_idx()),
        }
    }

    /// Explicit folder navigation, independent of terminal cwd observations.
    pub(crate) fn open_context_root(
        &mut self,
        root: &Path,
    ) -> Result<u64, String> {
        let root = root
            .canonicalize()
            .map_err(|error| format!("open context {}: {error}", root.display()))?;
        if !root.is_dir() {
            return Err(format!(
                "context root {} is not a directory",
                root.display()
            ));
        }
        let existing = self
            .router
            .position(|context| context.root.canonicalize().is_ok_and(|path| path == root));
        if let Some(index) = existing {
            self.switch_workspace(index);
        } else {
            let count = self.router.len();
            self.new_context_at_path(root.clone());
            if self.router.len() == count {
                return Err(format!("could not create context at {}", root.display()));
            }
        }
        let id = self.router.active().context_id;
        log::info!(
            "context_open: context_id={id} root={} created={}",
            root.display(),
            existing.is_none()
        );
        Ok(id)
    }

    /// Anchor the context `context_id` at `root`. An automatic name follows it.
    pub(crate) fn commit_context_root(
        &mut self,
        context_id: u64,
        root: &Path,
    ) -> Result<(), String> {
        let idx = self.resolve_context_idx(Some(context_id), "set_context_root")?;
        if !root.is_dir() {
            return Err(format!("{} is not a directory", root.display()));
        }
        self.router.get_mut(idx).root = root.to_path_buf();
        if matches!(self.router.get(idx).name, ContextName::Auto(_)) {
            let name = self.auto_context_name_for_path(context_id, root);
            self.router.get_mut(idx).name = ContextName::auto(name);
        }
        log::info!("set_context_root: context={context_id} root={}", root.display());
        self.mark_workspace_dirty();
        Ok(())
    }

    /// Mark the workspace dirty so the debounce flush in `update_preamble`
    /// picks it up on its next tick, instead of writing to disk synchronously
    /// on the UI thread for every call site that used to call
    /// `save_workspace_now` directly. No I/O here — just a flag.
    ///
    /// The debounce flush only runs inside a frame, and Plexi legitimately
    /// produces zero frames while fully idle (App Nap trap). Without a
    /// scheduled wake, a mutation that happens to be the host's last activity
    /// before it goes idle would never reach a frame where the debounce
    /// deadline is checked, and the workspace would stay unsaved
    /// indefinitely. On the 0→1 transition, arm a one-shot background wake
    /// through the sanctioned `ui_wake` seam (never a raw `request_repaint()`)
    /// timed to land after the debounce window, guaranteeing at least one
    /// later frame observes `workspace_dirty` and flushes it.
    pub(crate) fn mark_workspace_dirty(&mut self) {
        let was_clean = !self.workspace_dirty;
        self.workspace_dirty = true;
        if was_clean {
            self.schedule_workspace_save_wake(std::time::Duration::from_millis(
                crate::app::render::WORKSPACE_SAVE_DEBOUNCE_MS,
            ));
        }
    }

    pub(crate) fn schedule_workspace_save_wake(&self, delay: std::time::Duration) {
        let wake = std::sync::Arc::clone(&self.ui_wake);
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            wake.wake("workspace_dirty_flush");
        });
    }

    pub(crate) fn save_workspace_now(&mut self) -> bool {
        self.save_workspace_result().is_ok()
    }

    /// Why this session must not save its workspace, if its boot-time restore
    /// failed on an existing file.
    pub(crate) fn workspace_save_block(&self) -> Option<String> {
        self.workspace_load_failure
            .as_ref()
            .and_then(crate::workspace::WorkspaceLoadError::save_block)
    }

    /// Same save, but hands the cause back so the quit path can show it.
    pub(crate) fn save_workspace_result(&mut self) -> std::io::Result<()> {
        if let Some(block) = self.workspace_save_block() {
            log::error!("workspace_save: refused; {block}");
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, block));
        }
        let save_start = std::time::Instant::now();
        // Trees can also be simplified by egui, independently of pane commands.
        // Reconcile every window before snapshotting, even when UI is occluded.
        for window in &mut self.windows {
            let (old_focus, old_zoom) = (window.focused_pane, window.zoomed_pane);
            window.reconcile_stale_tiles();
            if (old_focus, old_zoom) != (window.focused_pane, window.zoomed_pane) {
                let message = format!(
                    "workspace save: reconciled stale focus/zoom window={} \
                     focus {:?} -> {:?} zoom {:?} -> {:?}",
                    window.window_id, old_focus, window.focused_pane, old_zoom, window.zoomed_pane
                );
                if window.focused_pane.is_none() && !window.panes.is_empty() {
                    log::warn!("{message} (window still has panes but no focus)");
                } else {
                    log::info!("{message}");
                }
            }
        }
        crate::platform::logging::mark_ui_phase(
            &self.ui_phase,
            crate::platform::logging::UiPhase::WorkspaceSave,
        );
        let mut saved_contexts = Vec::new();
        let mut saved_windows = Vec::new();

        for ctx in self.router.iter() {
            saved_contexts.push(ctx.clone());
        }

        for win in &self.windows {
            let saved_panes = win
                .panes
                .iter()
                .map(|(&id, pane)| crate::workspace::SavedPane {
                    id,
                    kind: crate::workspace::SavedPaneKind::Terminal,
                    cwd: pane.cwd().unwrap_or_else(|| win.path.clone()),
                    name: pane.name.clone(),
                    name_locked: pane.name_locked,
                })
                .collect();
            saved_windows.push(crate::workspace::SavedWindow {
                name: win.name.clone(),
                path: win.path.clone(),
                tree: win.tree.clone(),
                panes: saved_panes,
                focused_pane: win.focused_pane,
                grid_x: win.grid_x,
                grid_y: win.grid_y,
                window_id: win.window_id,
                context_id: win.context_id,
            });
        }

        let mut ws = WorkspaceFile {
            version: crate::workspace::CURRENT_VERSION,
            active_context: self.router.active_idx(),
            sidebar_visible: self.sidebar_visible,
            next_pane_id: self.host.next_pane_id(),
            contexts: saved_contexts,
            windows: saved_windows,
            context_active_window: self.context_active_window.clone(),
        };
        ws.repair();

        ws.save()
            .inspect_err(|e| log::error!("Failed to save workspace: {e}"))?;
        let save_duration = save_start.elapsed();
        log::info!("save_workspace_now: saved workspace in {save_duration:?}");
        Ok(())
    }
}

