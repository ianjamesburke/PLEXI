//! Layout operations on already-created panes: split, tab, close, move,
//! navigate, scroll.

use crate::app::PlexiApp;
use crate::host::context::{replace_child, Window};
use crate::host::keys::Direction;
use crate::host::pane::Pane;
use egui_term::BackendCommand;
use egui_tiles::{Container, Tile, TileId};
use plexi_host_model::model::PaneId;
use std::collections::HashMap;

pub(crate) enum SwapResult {
    Swapped {
        rect_a: egui::Rect,
        rect_b: egui::Rect,
    },
    AtBoundary,
    NoFocus,
}

/// Why a pane took focus after a close, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseFocusRule {
    TabSibling,
    SpatialNeighbour,
    HistoryTieBreak,
    History,
    LayoutSibling,
}

impl CloseFocusRule {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::TabSibling => "tab_sibling",
            Self::SpatialNeighbour => "spatial_neighbour",
            Self::HistoryTieBreak => "history_tie_break",
            Self::History => "history",
            Self::LayoutSibling => "layout_sibling",
        }
    }
}

/// Insert `new_pane_id` as a new tile next to `split_target` in `tree`.
/// Pure tile/tree manipulation — no PlexiApp state, no focus history.
///
/// With no target, splits the root; an empty tree gets a new root pane.
/// If `split_target`'s parent is already a Linear container in the requested
/// direction, inserts as a sibling. Otherwise wraps `split_target` and the new
/// tile in a fresh Linear container.
///
/// Returns the `TileId` of the newly inserted pane.
pub(crate) fn insert_split_tile(
    tree: &mut egui_tiles::Tree<PaneId>,
    split_target: Option<egui_tiles::TileId>,
    new_pane_id: PaneId,
    vertical: bool,
    new_pane_first: bool,
) -> egui_tiles::TileId {
    use egui_tiles::LinearDir;

    let new_tile = tree.tiles.insert_pane(new_pane_id);

    // An empty tree makes the new pane the root.
    let Some(raw_target) = split_target.or(tree.root) else {
        tree.root = Some(new_tile);
        return new_tile;
    };

    // LinearDir::Horizontal = side-by-side (left/right); Vertical = stacked (top/bottom).
    // `vertical` here means "split vertically" (new pane to the right), so we need Horizontal.
    let split_dir = if vertical {
        LinearDir::Horizontal
    } else {
        LinearDir::Vertical
    };
    let mut target = raw_target;
    while let Some(parent_id) = tree.tiles.parent_of(target) {
        let promote = matches!(
            tree.tiles.get(parent_id),
            Some(Tile::Container(Container::Tabs(_)))
        );
        if !promote {
            break;
        }
        target = parent_id;
    }

    if let Some(Tile::Container(Container::Linear(linear))) = tree.tiles.get_mut(target) {
        if linear.dir == split_dir {
            if new_pane_first {
                linear.children.insert(0, new_tile);
            } else {
                linear.children.push(new_tile);
            }
            return new_tile;
        }
    }
    let parent = tree.tiles.parent_of(target);

    let inserted_as_sibling = if let Some(parent_id) = parent {
        if let Some(Tile::Container(Container::Linear(linear))) = tree.tiles.get_mut(parent_id) {
            if linear.dir == split_dir {
                if let Some(pos) = linear.children.iter().position(|&c| c == target) {
                    let insert_pos = if new_pane_first { pos } else { pos + 1 };
                    linear.children.insert(insert_pos, new_tile);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };

    if !inserted_as_sibling {
        let ordered = if new_pane_first {
            vec![new_tile, target]
        } else {
            vec![target, new_tile]
        };
        let container_tile = if vertical {
            tree.tiles.insert_horizontal_tile(ordered)
        } else {
            tree.tiles.insert_vertical_tile(ordered)
        };
        if let Some(parent_id) = parent {
            if let Some(Tile::Container(parent_container)) = tree.tiles.get_mut(parent_id) {
                replace_child(parent_container, target, container_tile);
            }
        } else {
            tree.root = Some(container_tile);
        }
    }

    new_tile
}

/// A pane [`PlexiApp::unlink_pane_tile`] took out of its window.
pub(crate) struct Unlinked {
    pub(crate) pane_id: PaneId,
    /// Dropping it ends its process.
    pub(crate) _pane: Option<Pane>,
}

impl PlexiApp {
    /// Split the focused pane and start a terminal in the new half: to the
    /// right when `vertical`, else below.
    pub(crate) fn split_focused(&mut self, vertical: bool) -> Option<PaneId> {
        let win_idx = self.active_window;
        let window = &self.windows[win_idx];
        let old_window_id = window.window_id;
        let old_focus = window.focused_pane;
        let focused = window.find_first_pane_in(old_focus?)?;
        // A split beside a tab goes beside the whole tab group.
        let target_tile = window
            .find_ancestor_tabs(focused)
            .map_or(focused, |(tabs, _)| tabs);
        let context = self.pane_context_env_for_window(win_idx);
        let cwd = self.resolve_new_pane_cwd(None);
        let launch = self.terminal_launch(context, cwd, None);
        let placed = self
            .construct_terminal(launch)
            .map_err(|error| error.to_string())
            .and_then(|pane| {
                self.install_split(
                    super::create::SplitPlacement {
                        win_idx,
                        target_tile,
                        vertical,
                        new_pane_first: false,
                        keep_focus: false,
                    },
                    pane,
                )
            });
        match placed {
            Ok(pane_id) => {
                self.push_focus_history(old_window_id, old_focus);
                self.record_focused_pane_memory();
                Some(pane_id)
            }
            Err(error) => {
                log::error!("split_focused: {error}");
                self.notice(&error);
                None
            }
        }
    }

    /// Construct `launch` and open it as a tab beside `anchor`; see
    /// [`Self::install_tab`].
    pub(crate) fn new_tab(
        &mut self,
        target_win_idx: usize,
        anchor: Option<PaneId>,
        launch: super::create::TerminalLaunch,
    ) -> Result<PaneId, String> {
        self.windows
            .get(target_win_idx)
            .ok_or_else(|| format!("window idx {target_win_idx} does not exist"))?;
        let pane = self
            .construct_terminal(launch)
            .map_err(|error| error.to_string())?;
        self.install_tab(target_win_idx, anchor, pane)
    }

    /// Install a constructed terminal as a tab beside `anchor` in
    /// `target_win_idx`. `anchor` is the pane the caller selected, never the
    /// window's focus at call time; `None` is only valid for an empty window,
    /// whose first pane becomes the tree root.
    pub(crate) fn install_tab(
        &mut self,
        target_win_idx: usize,
        anchor: Option<PaneId>,
        pane: Pane,
    ) -> Result<PaneId, String> {
        let new_id = pane.id;
        // Empty context (welcome screen): the first pane becomes the tree root.
        if anchor.is_none() && self.windows[target_win_idx].panes.is_empty() {
            log::info!(
                "install_tab (empty context): target_win_idx={target_win_idx} pane_id={new_id}"
            );
            let ctx = &mut self.windows[target_win_idx];
            ctx.panes
                .insert(new_id, pane)
                .map_err(|_| format!("pane id {new_id} is already installed"))?;
            let pane_tile = ctx.tree.tiles.insert_pane(new_id);
            let tab_tile = ctx.tree.tiles.insert_tab_tile(vec![pane_tile]);
            ctx.tree.root = Some(tab_tile);
            ctx.navigate_to(pane_tile);
            ctx.simplify_and_reconcile();
            return Ok(new_id);
        }
        let anchor = anchor.ok_or("a tab needs an anchor pane in a non-empty window")?;
        if !self.windows[target_win_idx].panes.contains_key(&anchor) {
            return Err(format!(
                "anchor pane {anchor} is not in window idx={target_win_idx}"
            ));
        }
        let focused = self.windows[target_win_idx]
            .tree
            .tiles
            .find_pane(&anchor)
            .ok_or_else(|| format!("anchor pane {anchor} has no tile"))?;
        let old_window_id = self.windows[target_win_idx].window_id;
        let old_focus = self.windows[target_win_idx].focused_pane;
        log::info!("install_tab: target_win_idx={target_win_idx} anchor={anchor} pane_id={new_id}");
        self.windows[target_win_idx]
            .panes
            .insert(new_id, pane)
            .map_err(|_| format!("pane id {new_id} is already installed"))?;
        self.push_focus_history(old_window_id, old_focus);
        self.insert_pane_as_tab(target_win_idx, focused, new_id, true);
        Ok(new_id)
    }

    /// Install `new_id` (already in the window's pane map) as a tab beside the
    /// `focused` pane tile, focusing it when `focus`. Joins the tile's tab
    /// group, or wraps the tile in a new one.
    pub(crate) fn insert_pane_as_tab(
        &mut self,
        target_win_idx: usize,
        focused: egui_tiles::TileId,
        new_id: PaneId,
        focus: bool,
    ) {
        let ctx = &mut self.windows[target_win_idx];
        let new_tile = ctx.tree.tiles.insert_pane(new_id);

        if let Some((tabs_id, _)) = ctx.find_ancestor_tabs(focused) {
            if let Some(Tile::Container(Container::Tabs(tabs))) = ctx.tree.tiles.get_mut(tabs_id) {
                tabs.add_child(new_tile);
                if focus {
                    tabs.set_active(new_tile);
                }
            }
        } else {
            let parent = ctx.tree.tiles.parent_of(focused);
            let tab_tile = ctx.tree.tiles.insert_tab_tile(vec![focused, new_tile]);

            if let Some(Tile::Container(Container::Tabs(tabs))) = ctx.tree.tiles.get_mut(tab_tile) {
                tabs.set_active(if focus { new_tile } else { focused });
            }

            if let Some(parent_id) = parent {
                if let Some(Tile::Container(parent_container)) = ctx.tree.tiles.get_mut(parent_id) {
                    replace_child(parent_container, focused, tab_tile);
                }
            } else {
                ctx.tree.root = Some(tab_tile);
            }
        }

        if focus {
            ctx.navigate_to(new_tile);
        }
        ctx.simplify_and_reconcile();
    }

    /// The directory a tab in `win_idx` beside `anchor` starts in: the
    /// window's context root, else the anchor's directory, else home.
    pub(crate) fn tab_cwd(&self, win_idx: usize, anchor: Option<PaneId>) -> std::path::PathBuf {
        let window = &self.windows[win_idx];
        self.pane_context_env_for_context(window.context_id)
            .root
            .or_else(|| {
                let tile = window.tree.tiles.find_pane(&anchor?)?;
                window.get_focused_pane_cwd(tile)
            })
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("/"))
    }

    /// The pane the keyboard "new tab" acts on: the first pane under the
    /// active window's focus.
    pub(crate) fn focused_tab_anchor(&self, win_idx: usize) -> Option<PaneId> {
        let win = self.windows.get(win_idx)?;
        let tile = win
            .focused_pane
            .and_then(|tile| win.find_first_pane_in(tile))?;
        match win.tree.tiles.get(tile) {
            Some(Tile::Pane(pane_id)) => Some(*pane_id),
            _ => None,
        }
    }

    pub(crate) fn cycle_tab(&mut self, forward: bool) {
        let ctx = &self.windows[self.active_window];
        let Some(focused) = ctx.focused_pane else {
            return;
        };

        let Some((tabs_id, _)) = ctx.find_ancestor_tabs(focused) else {
            return;
        };

        let Some(Tile::Container(Container::Tabs(tabs))) = ctx.tree.tiles.get(tabs_id) else {
            return;
        };

        let children = &tabs.children;
        if children.len() < 2 {
            return;
        }

        let active_idx = tabs
            .active
            .and_then(|a| children.iter().position(|&c| c == a))
            .unwrap_or(0);

        let new_idx = if forward {
            (active_idx + 1) % children.len()
        } else {
            (active_idx + children.len() - 1) % children.len()
        };
        let target = children[new_idx];

        let ctx = &mut self.windows[self.active_window];
        if let Some(Tile::Container(Container::Tabs(tabs))) = ctx.tree.tiles.get_mut(tabs_id) {
            tabs.set_active(target);
        }

        if let Some(pane_tile) = ctx.find_first_pane_in(target) {
            if ctx.zoomed_pane.is_some() {
                ctx.zoom_to(pane_tile);
            } else {
                ctx.navigate_to(pane_tile);
            }
        }
    }

    pub(crate) fn switch_to_tab(&mut self, container_tile: TileId, idx: usize) {
        let ctx = &self.windows[self.active_window];
        let Some(Tile::Container(Container::Tabs(tabs))) = ctx.tree.tiles.get(container_tile)
        else {
            return;
        };
        let children = &tabs.children;
        if idx >= children.len() {
            return;
        };
        let target = children[idx];

        let ctx = &mut self.windows[self.active_window];
        if let Some(Tile::Container(Container::Tabs(tabs))) = ctx.tree.tiles.get_mut(container_tile)
        {
            tabs.set_active(target);
        }

        if let Some(pane_tile) = ctx.find_first_pane_in(target) {
            if ctx.zoomed_pane.is_some() {
                ctx.zoom_to(pane_tile);
            } else {
                ctx.navigate_to(pane_tile);
            }
        }
        log::info!("tab_click: switched to tab index={idx} in container={container_tile:?}");
    }

    pub(crate) fn reorder_tab(
        &mut self,
        container_tile: TileId,
        from_idx: usize,
        to_idx: usize,
    ) -> bool {
        let ctx = &mut self.windows[self.active_window];
        let Some(Tile::Container(Container::Tabs(tabs))) = ctx.tree.tiles.get_mut(container_tile)
        else {
            return false;
        };
        let len = tabs.children.len();
        if from_idx >= len || to_idx >= len || from_idx == to_idx {
            return false;
        }

        let moved = tabs.children.remove(from_idx);
        tabs.children.insert(to_idx, moved);
        log::info!("tab_reorder: container={container_tile:?} from_idx={from_idx} to_idx={to_idx}");
        true
    }

    pub(crate) fn close_focused(&mut self) {
        let focused = match self.windows[self.active_window]
            .focused_pane
            .and_then(|tile| self.windows[self.active_window].find_first_pane_in(tile))
        {
            Some(f) => f,
            None => return,
        };
        self.close_tile(self.active_window, focused);
    }

    /// Close a specific pane by its PaneId (the u64 backend ID, not the TileId).
    /// Searches all contexts to find the tile containing this pane.
    pub(crate) fn close_pane_by_id(&mut self, pane_id: PaneId) {
        // Find which context and tile owns this pane_id.
        for ctx_idx in 0..self.windows.len() {
            if let Some(tile_id) = self.windows[ctx_idx].tree.tiles.find_pane(&pane_id) {
                if !self.windows[ctx_idx].panes.contains_key(&pane_id) {
                    return;
                }
                let ctx_id = self.windows[ctx_idx].context_id;
                self.close_tile(ctx_idx, tile_id);
                // Mirror the guard in execute_close_pane: if the window is now empty
                // and there are other pages in the same context, delete the zombie window.
                // Without this, the window stays in self.windows[] as a phantom grid cell.
                if self.windows[ctx_idx].panes.is_empty() {
                    let pages_in_context = self
                        .windows
                        .iter()
                        .filter(|w| w.context_id == ctx_id)
                        .count();
                    if pages_in_context > 1 {
                        log::info!(
                            "close_pane_by_id: window {ctx_idx} empty, {pages_in_context} pages in context {ctx_id} — deleting zombie window"
                        );
                        self.delete_window(ctx_idx);
                    }
                }
                return;
            }
        }
    }

    /// Close the pane in `tile_id`, ending its process.
    pub(crate) fn close_tile(&mut self, win_idx: usize, tile_id: TileId) {
        if let Some(unlinked) = self.unlink_pane_tile(win_idx, tile_id) {
            log::info!("close_tile: closed pane_id={}", unlinked.pane_id);
            self.mark_workspace_dirty();
        }
    }

    /// Take the pane in `tile_id` out of its window with the layout and focus
    /// fixups a close does: sibling shares and the active tab settle, focus
    /// goes to the successor [`Self::choose_focus_after_close`] picks when the
    /// tile held it, and zoom on it clears. The pane is returned, not dropped,
    /// and no close side effect runs: a close and a move both call this.
    pub(crate) fn unlink_pane_tile(&mut self, ctx_idx: usize, tile_id: TileId) -> Option<Unlinked> {
        let Some(Tile::Pane(pane_id)) = self.windows.get(ctx_idx)?.tree.tiles.get(tile_id) else {
            return None;
        };
        let pane_id = *pane_id;
        if !self.windows[ctx_idx].panes.contains_key(&pane_id) {
            return None;
        }
        // Snapshot focus/zoom state before any mutation so Phase 2 guards are accurate.
        let is_focused = self.windows[ctx_idx]
            .focused_pane
            .and_then(|focused| self.windows[ctx_idx].find_first_pane_in(focused))
            == Some(tile_id);
        let is_zoomed = self.windows[ctx_idx].zoomed_pane == Some(tile_id);
        let is_background_window = ctx_idx != self.active_window;

        // Phase 1: Read-only — determine container type.
        let parent_info = self.windows[ctx_idx].find_logical_parent(tile_id);

        if let Some((parent_id, child_in_parent)) = parent_info {
            let sibling_info = {
                let ctx: &Window = &self.windows[ctx_idx];
                if let Some(Tile::Container(container)) = ctx.tree.tiles.get(parent_id) {
                    let children: Vec<TileId> = container.children().copied().collect();
                    children
                        .iter()
                        .position(|&c| c == child_in_parent)
                        .map(|pos| {
                            let sibling = if pos + 1 < children.len() {
                                children[pos + 1]
                            } else {
                                children[pos - 1]
                            };
                            let is_tabs = matches!(container, Container::Tabs(_));
                            let is_linear = matches!(container, Container::Linear(_));
                            // Only treat this as an active-tab close if the closing child
                            // was actually the selected tab. Closing an inactive tab must
                            // not switch the active tab to a different sibling.
                            let is_active_tab = if let Container::Tabs(tabs) = container {
                                tabs.active == Some(child_in_parent)
                            } else {
                                false
                            };
                            (sibling, is_tabs, is_linear, is_active_tab, children)
                        })
                } else {
                    None
                }
            };

            if let Some((sibling, is_tabs, is_linear, is_active_tab, all_children)) = sibling_info {
                // Phase 2: Mutable — update container state.
                // For tabs: only switch the active tab when the closing tile was the active one.
                // Switching away from an already-active sibling would steal focus from a
                // pane the user chose to focus.
                let ctx = &mut self.windows[ctx_idx];
                if is_tabs && is_active_tab {
                    if let Some(Tile::Container(Container::Tabs(tabs))) =
                        ctx.tree.tiles.get_mut(parent_id)
                    {
                        tabs.set_active(sibling);
                    }
                }
                if is_linear {
                    if let Some(Tile::Container(Container::Linear(linear))) =
                        ctx.tree.tiles.get_mut(parent_id)
                    {
                        for &child in &all_children {
                            linear.shares.set_share(child, 1.0);
                        }
                    }
                }

                // tabs.set_active was already updated above so egui_tiles stays valid
                // even when closing a background active tab; but that must not move
                // focused_pane to the new active tab's pane.
            }
        }

        // Only transfer focus when the closed tile was focused. The selection is
        // deliberately window-local: closing a pane never switches windows.
        let next = is_focused
            .then(|| self.choose_focus_after_close(ctx_idx, tile_id))
            .flatten()
            .map(|(new_focus, rule)| {
                log::info!("close_tile: focus rule={} -> {new_focus:?}", rule.as_str());
                new_focus
            });

        // Phase 3: Remove tile and extract pane — defer drop so background plugins can be parked.
        let pane = {
            let ctx = &mut self.windows[ctx_idx];
            if let Some(parent_id) = ctx.tree.tiles.parent_of(tile_id) {
                if let Some(Tile::Container(parent)) = ctx.tree.tiles.get_mut(parent_id) {
                    parent.remove_child(tile_id);
                }
            }

            ctx.tree.tiles.remove(tile_id);
            let removed = ctx.take_pane(pane_id);

            // Only update focused_pane when focus actually needs to transfer.
            // A background-pane close must not steal focus from the current pane.
            if let Some(new_focus) = next {
                if is_background_window {
                    log::info!(
                        "close_tile: background window focus fallback -> {:?}",
                        new_focus
                    );
                }
                log::info!("close_tile: focus -> {:?}", new_focus);
                ctx.navigate_to(new_focus);
            } else if is_focused {
                // Closed tile was focused but no sibling found — clear focus.
                log::info!("close_tile: focus -> None (no sibling)");
                ctx.focused_pane = None;
            }

            // Clear zoom if the zoomed tile was closed. Render-time validation also does
            // this, but clearing it here avoids a one-frame inconsistency where
            // ToggleZoom sees zoomed_pane pointing at a dead tile.
            if is_zoomed {
                ctx.clear_zoom();
                log::info!("close_tile: cleared stale zoom (closed tile was zoomed)");
            }

            // Unconditional: simplify can re-id a surviving focused pane into
            // a Tabs container even when the closed pane was not focused.
            ctx.simplify_and_reconcile();

            removed
        };
        Some(Unlinked {
            pane_id,
            _pane: pane,
        })
    }

    /// Choose focus after closing a focused tile without leaving its window.
    /// The first rule that finds a visible pane wins:
    ///
    /// 1. The tab that took the closed tab's place.
    /// 2. The pane below or above, else left or right, as drawn. When both
    ///    sides exist, the one focused more recently wins.
    /// 3. The window's most recently focused pane.
    /// 4. The next pane in the layout.
    fn choose_focus_after_close(
        &self,
        ctx_idx: usize,
        closing_tile: TileId,
    ) -> Option<(TileId, CloseFocusRule)> {
        let window = self.windows.get(ctx_idx)?;
        let is_visible_pane = |tile_id: TileId| {
            tile_id != closing_tile
                && window.tree.active_tiles().contains(&tile_id)
                && matches!(window.tree.tiles.get(tile_id), Some(Tile::Pane(pane_id))
                    if window.panes.contains_key(pane_id))
        };
        let newest_in_history = |candidates: &[TileId]| {
            self.pane_focus_history
                .iter()
                .rev()
                .find(|(window_id, tile_id)| {
                    *window_id == window.window_id && candidates.contains(tile_id)
                })
                .map(|(_, tile_id)| *tile_id)
        };
        // Both sides of an adjacency tier are equally adjacent: history breaks
        // the tie, else the first candidate (below, or left) wins.
        let pick_neighbour = |candidates: &[TileId]| -> Option<(TileId, CloseFocusRule)> {
            let first = *candidates.first()?;
            if candidates.len() > 1 {
                if let Some(tile_id) = newest_in_history(candidates) {
                    return Some((tile_id, CloseFocusRule::HistoryTieBreak));
                }
            }
            Some((first, CloseFocusRule::SpatialNeighbour))
        };

        // 1. Tab sibling.
        if let Some((parent_id, child_in_parent)) = window.find_logical_parent(closing_tile) {
            if let Some(Tile::Container(Container::Tabs(tabs))) = window.tree.tiles.get(parent_id) {
                if let Some(tile_id) = tabs
                    .active
                    .filter(|active| *active != child_in_parent)
                    .and_then(|active| window.find_first_pane_in(active))
                    .filter(|tile_id| is_visible_pane(*tile_id))
                {
                    return Some((tile_id, CloseFocusRule::TabSibling));
                }
            }
        }

        // 2. Spatial neighbour.
        for sides in [
            [Direction::Down, Direction::Up],
            [Direction::Left, Direction::Right],
        ] {
            let candidates: Vec<TileId> = sides
                .into_iter()
                .filter_map(|dir| window.find_pane_in_direction_from(closing_tile, dir))
                .filter(|tile_id| is_visible_pane(*tile_id))
                .collect();
            if let Some(choice) = pick_neighbour(&candidates) {
                return Some(choice);
            }
        }

        // 3. History, only when no pane is adjacent.
        if let Some(tile_id) = self
            .pane_focus_history
            .iter()
            .rev()
            .find(|(window_id, tile_id)| {
                *window_id == window.window_id && is_visible_pane(*tile_id)
            })
            .map(|(_, tile_id)| *tile_id)
        {
            return Some((tile_id, CloseFocusRule::History));
        }

        // 4. Next in the layout.
        window
            .tree
            .active_tiles()
            .into_iter()
            .find(|tile_id| is_visible_pane(*tile_id))
            .map(|tile_id| (tile_id, CloseFocusRule::LayoutSibling))
    }

    /// Select a deterministic pane for a window that has none focused.
    ///
    /// Laid-out windows use their spatially leftmost active pane. Before the
    /// first render there are no rects yet, so retain structural tree order as
    /// a stable fallback rather than leaving a non-empty window focusless.
    pub(crate) fn leftmost_pane_in_window(&self, window_idx: usize) -> Option<TileId> {
        let dest = self.windows.get(window_idx)?;
        let active_panes: Vec<TileId> = dest
            .tree
            .active_tiles()
            .into_iter()
            .filter(|tile_id| matches!(dest.tree.tiles.get(*tile_id), Some(Tile::Pane(_))))
            .collect();

        active_panes
            .iter()
            .filter_map(|tile_id| dest.tree.tiles.rect(*tile_id).map(|rect| (*tile_id, rect)))
            .min_by(|(_, a), (_, b)| {
                a.left()
                    .partial_cmp(&b.left())
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(
                        a.top()
                            .partial_cmp(&b.top())
                            .unwrap_or(std::cmp::Ordering::Equal),
                    )
            })
            .map(|(tile_id, _)| tile_id)
            .or_else(|| {
                dest.tree
                    .root()
                    .and_then(|root| dest.find_first_pane_in(root))
            })
            .or_else(|| active_panes.into_iter().next())
    }

    /// Move focus or active page in `dir`, returning whether navigation succeeded.
    pub(crate) fn navigate(&mut self, dir: Direction) -> bool {
        let (dx, dy) = match dir {
            Direction::Left => (-1, 0),
            Direction::Right => (1, 0),
            Direction::Up => (0, -1),
            Direction::Down => (0, 1),
        };

        let ctx = &self.windows[self.active_window];
        let pane_neighbor = ctx
            .focused_pane
            .and_then(|focused| ctx.find_pane_in_direction_from(focused, dir));

        let moved = if let Some(target) = pane_neighbor {
            self.windows[self.active_window].navigate_to(target);
            true
        } else if dir == Direction::Left {
            log::info!("navigate({:?}): falling through to page navigation", dir);
            let old_active_window = self.active_window;
            self.navigate_page(dx, dy);
            self.active_window != old_active_window
        } else if dy != 0 {
            // Vertical boundary: jump to the first or last window in the current
            // workspace Down at bottom → last window;
            // Up at top → first window. This is a list-end jump, not a one-step move.
            let ws_id = self.router.active().context_id;
            let jump_idx = if dy < 0 {
                self.windows
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| w.context_id == ws_id)
                    .min_by_key(|(_, w)| (w.grid_y, w.grid_x))
                    .map(|(i, _)| i)
            } else {
                self.windows
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| w.context_id == ws_id)
                    .max_by_key(|(_, w)| (w.grid_y, w.grid_x))
                    .map(|(i, _)| i)
            };
            if let Some(idx) = jump_idx {
                if idx != self.active_window {
                    log::info!(
                        "navigate({:?}): jumping to {} window in workspace",
                        dir,
                        if dy < 0 { "first" } else { "last" }
                    );
                    self.active_window = idx;
                    let w = &self.windows[idx];
                    let wid = w.window_id;
                    self.context_active_window.insert(ws_id, wid);
                    self.record_context_visit(wid);
                    if let Some(tile_id) = self.leftmost_pane_in_window(idx) {
                        log::info!("navigate({:?}): focused_pane → leftmost {:?}", dir, tile_id);
                        self.windows[idx].navigate_to(tile_id);
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            log::info!("navigate({:?}): falling through to page navigation", dir);
            let old_active_window = self.active_window;
            self.navigate_page(dx, dy);
            self.active_window != old_active_window
        };
        moved
    }

    pub(crate) fn swap_pane(&mut self, dir: Direction) -> SwapResult {
        use egui_tiles::Tile;
        let active = self.active_window;
        let Some(focused) = self.windows[active]
            .focused_pane
            .and_then(|tile| self.windows[active].find_first_pane_in(tile))
        else {
            return SwapResult::NoFocus;
        };

        let pane_a = match self.windows[active].tree.tiles.get(focused) {
            Some(Tile::Pane(id)) => *id,
            _ => return SwapResult::NoFocus,
        };

        if !self.windows[active].panes.contains_key(&pane_a) {
            return SwapResult::NoFocus;
        }
        let neighbor = self.windows[active].find_pane_in_direction_from(focused, dir);
        let Some(neighbor) = neighbor else {
            log::info!("swap_pane({:?}): at boundary or stale neighbor", dir);
            return SwapResult::AtBoundary;
        };
        let Some(Tile::Pane(pane_b)) = self.windows[active].tree.tiles.get(neighbor) else {
            return SwapResult::NoFocus;
        };
        if !self.windows[active].panes.contains_key(pane_b) {
            return SwapResult::NoFocus;
        }

        let ctx = &mut self.windows[active];
        let rect_a = ctx.tree.tiles.rect(focused).unwrap_or(egui::Rect::ZERO);
        let rect_b = ctx.tree.tiles.rect(neighbor).unwrap_or(egui::Rect::ZERO);

        let pane_b = match ctx.tree.tiles.get(neighbor) {
            Some(Tile::Pane(id)) => *id,
            _ => return SwapResult::NoFocus,
        };

        if ctx.swap_tile_occupants(focused, neighbor).is_none() {
            return SwapResult::NoFocus;
        }

        // Focus follows content: move focus to the tile now containing this pane.
        ctx.navigate_to(neighbor);

        self.record_focused_pane_memory();

        log::info!(
            "swap_pane({:?}): pane {} ↔ pane {} (tiles {:?} ↔ {:?})",
            dir,
            pane_a,
            pane_b,
            focused,
            neighbor
        );

        SwapResult::Swapped { rect_a, rect_b }
    }

    /// Send the focused pane in `dir` without following focus.
    ///
    /// Within-window: swaps tile contents like `swap_pane` but keeps focus on
    /// the **original tile** — the neighbor's pane ends up under the cursor.
    ///
    /// At boundary (no neighbor within this window):
    /// - L/R: delegates to `send_pane_to_adjacent_window` — pane moves to the
    ///   adjacent grid window; focus stays on whatever pane remains in the source
    ///   window. If the source becomes empty, returns `AtBoundary` (edge-pulse).
    /// - U/D: always returns `AtBoundary` (edge-pulse only; no row-boundary move).
    pub(crate) fn send_pane(&mut self, dir: Direction) -> SwapResult {
        use egui_tiles::Tile;
        let active = self.active_window;

        let Some(focused) = self.windows[active].focused_pane else {
            return SwapResult::NoFocus;
        };

        let pane_a = match self.windows[active].tree.tiles.get(focused) {
            Some(Tile::Pane(id)) => *id,
            _ => return SwapResult::NoFocus,
        };

        let neighbor = self.windows[active].find_pane_in_direction_from(focused, dir);

        let Some(neighbor) = neighbor else {
            log::info!("send_pane({:?}): at boundary within window", dir);
            // For L/R, try cross-window send. For U/D, edge-pulse.
            return SwapResult::AtBoundary;
        };

        let ctx = &mut self.windows[active];
        let rect_a = ctx.tree.tiles.rect(focused).unwrap_or(egui::Rect::ZERO);
        let rect_b = ctx.tree.tiles.rect(neighbor).unwrap_or(egui::Rect::ZERO);

        let pane_b = match ctx.tree.tiles.get(neighbor) {
            Some(Tile::Pane(id)) => *id,
            _ => return SwapResult::NoFocus,
        };

        if ctx.swap_tile_occupants(focused, neighbor).is_none() {
            return SwapResult::NoFocus;
        }

        // Focus stays on the original tile (now containing pane_b).
        // focused_pane is unchanged — it already points at `focused`.
        log::info!(
            "send_pane({:?}): pane {} ↔ pane {} (tiles {:?} ↔ {:?}), focus stays at {:?}",
            dir,
            pane_a,
            pane_b,
            focused,
            neighbor,
            focused
        );

        SwapResult::Swapped { rect_a, rect_b }
    }

    /// Move the focused pane to an adjacent grid window without following focus.
    ///
    /// Unlike `move_focused_pane_to_adjacent_window`, the active window stays
    /// on the source and focus stays on whatever pane fills the vacated slot.
    ///
    /// Returns `true` if the pane was moved (source still has panes remaining),
    /// `false` if there is no adjacent window or the source would become empty
    /// (caller shows the edge pulse for both cases).
    pub(crate) fn send_pane_to_adjacent_window(&mut self, dir: Direction) -> bool {
        let src_idx = self.active_window;

        // Peek: does the source window have more than one pane?
        // If it has only one pane, moving it out empties the source — no pane
        // to stay focused on, so we edge-pulse instead.
        if self.windows[src_idx].panes.len() <= 1 {
            log::info!(
                "send_pane_to_adjacent_window({:?}): source would become empty — edge pulse",
                dir
            );
            return false;
        }

        // Delegate the actual move (this sets active_window = adj_idx). It also
        // settles the source window's focus on the pane that filled the
        // vacated slot (stint 1230); re-assigning a tile id computed before the
        // move would undo that, since simplify can re-id the pane.
        let moved = self.move_focused_pane_to_adjacent_window(dir);
        if !moved {
            return false;
        }

        // Restore active window to source (which survived since it had >1 pane).
        // find the source by its previously known index — it may have shifted if adj
        // was deleted, but since source had >1 pane it was never deleted.
        self.active_window = src_idx;

        log::info!(
            "send_pane_to_adjacent_window({:?}): pane sent, focus stays at source window",
            dir
        );

        true
    }

    /// Move the focused pane to the first (`end=false`, Cmd+Ctrl+K) or last
    /// (`end=true`, Cmd+Ctrl+J) column position in the current context row by
    /// creating a new window at that boundary. Returns `true` if the move
    /// happened; `false` if the pane is already alone at the target boundary
    /// (caller should show the edge pulse).
    pub(crate) fn move_focused_pane_to_row_boundary(&mut self, end: bool) -> bool {
        use egui_tiles::Tile;

        let src_idx = self.active_window;

        let Some(focused_tile) = self.windows[src_idx].focused_pane else {
            log::info!("move_focused_pane_to_row_boundary(end={end}): no focused tile");
            return false;
        };

        let src_pane_id = match self.windows[src_idx].tree.tiles.get(focused_tile) {
            Some(Tile::Pane(id)) => *id,
            _ => {
                log::info!(
                    "move_focused_pane_to_row_boundary(end={end}): focused tile is not a pane"
                );
                return false;
            }
        };

        let src_grid_y = self.windows[src_idx].grid_y;
        let src_grid_x = self.windows[src_idx].grid_x;
        let ws_id = self.windows[src_idx].context_id;

        // Edge pulse if pane is already alone at the target boundary.
        if self.windows[src_idx].panes.len() == 1 {
            let boundary_x = self
                .windows
                .iter()
                .filter(|w| w.context_id == ws_id && w.grid_y == src_grid_y)
                .map(|w| w.grid_x)
                .reduce(if end { u32::max } else { u32::min });
            let at_boundary = boundary_x == Some(src_grid_x);
            if at_boundary {
                log::info!(
                    "move_focused_pane_to_row_boundary(end={end}): \
                     pane {src_pane_id} already at boundary — edge pulse"
                );
                return false;
            }
        }

        if !self.windows[src_idx].panes.contains_key(&src_pane_id) {
            log::info!(
                "move_focused_pane_to_row_boundary(end={end}): pane {src_pane_id} has no runtime"
            );
            return false;
        }

        let cwd = self.windows[src_idx]
            .get_focused_pane_cwd(focused_tile)
            .unwrap_or_else(|| self.router.active().root.clone());

        let next_src_focus = self.windows[src_idx].find_next_focus(focused_tile);

        // Detach pane from source window's tile tree.
        let extracted_pane = {
            let ctx = &mut self.windows[src_idx];
            if let Some(parent_id) = ctx.tree.tiles.parent_of(focused_tile) {
                if let Some(Tile::Container(parent)) = ctx.tree.tiles.get_mut(parent_id) {
                    parent.remove_child(focused_tile);
                }
            }
            ctx.tree.tiles.remove(focused_tile);
            let pane = ctx.take_pane(src_pane_id);
            ctx.focused_pane = next_src_focus;
            ctx.simplify_and_reconcile();
            pane
        };

        let Some(pane) = extracted_pane else {
            log::info!("move_focused_pane_to_row_boundary(end={end}): pane {src_pane_id} disappeared during extraction");
            return false;
        };

        // Delete source window if empty (compact_workspace_grid runs inside
        // delete_window, reassigning grid_x values).
        if self.windows[src_idx].panes.is_empty() && self.windows.len() > 1 {
            log::info!(
                "move_focused_pane_to_row_boundary(end={end}): \
                 source window ({},{src_grid_y}) empty — deleting",
                self.windows[src_idx].grid_x,
            );
            self.delete_window(src_idx);
        }

        // Compute the target grid_x after any compaction from delete_window.
        let new_x = if end {
            let max_x = self
                .windows
                .iter()
                .filter(|w| w.context_id == ws_id && w.grid_y == src_grid_y)
                .map(|w| w.grid_x)
                .max();
            max_x.map(|x| x + 1).unwrap_or(0)
        } else {
            // Shift all same-row windows right to open grid_x=0.
            for w in self.windows.iter_mut() {
                if w.context_id == ws_id && w.grid_y == src_grid_y {
                    w.grid_x += 1;
                }
            }
            0
        };

        log::info!(
            "move_focused_pane_to_row_boundary(end={end}): \
             pane {src_pane_id} → new window ({new_x},{src_grid_y})"
        );

        let mut new_tree =
            egui_tiles::Tree::empty(format!("tree_boundary_{}", self.next_window_id));
        let new_tile = new_tree.tiles.insert_pane(src_pane_id);
        new_tree.root = Some(new_tile);
        let mut new_panes = HashMap::new();
        new_panes.insert(src_pane_id, pane);

        let win_id = self.next_window_id;
        self.next_window_id += 1;

        self.windows.push(crate::host::context::Window {
            name: String::new(),
            path: cwd,
            tree: new_tree,
            panes: (new_panes).into(),
            focused_pane: Some(new_tile),
            zoomed_pane: None,
            grid_x: new_x,
            grid_y: src_grid_y,
            window_id: win_id,
            context_id: ws_id,
        });

        self.active_window = self.windows.len() - 1;
        self.windows[self.active_window].simplify_and_reconcile();
        self.context_active_window.insert(ws_id, win_id);
        self.record_context_visit(win_id);

        true
    }

    /// Move the focused pane from the active window into the adjacent window in
    /// `dir`. Returns `true` if the move happened; `false` if there is no
    /// adjacent window in that direction (caller should show the edge pulse).
    pub(crate) fn move_focused_pane_to_adjacent_window(&mut self, dir: Direction) -> bool {
        use egui_tiles::Tile;

        let (dx, dy): (i32, i32) = match dir {
            Direction::Left => (-1, 0),
            Direction::Right => (1, 0),
            Direction::Up => (0, -1),
            Direction::Down => (0, 1),
        };

        let src_idx = self.active_window;
        let cur_x = self.windows[src_idx].grid_x;
        let cur_y = self.windows[src_idx].grid_y;
        let ws_id = self.router.active().context_id;

        // Find the index of the adjacent window in the direction of movement.
        let adj_idx = {
            let pages: Vec<(u32, u32, u64)> = self
                .windows
                .iter()
                .map(|w| (w.grid_x, w.grid_y, w.context_id))
                .collect();
            if dx != 0 {
                let tx = cur_x as i32 + dx;
                if tx < 0 {
                    log::info!(
                        "move_focused_pane_to_adjacent_window({dir:?}): target x is negative"
                    );
                    return false;
                }
                let tx = tx as u32;
                pages
                    .iter()
                    .position(|&(gx, gy, ws)| gx == tx && gy == cur_y && ws == ws_id)
            } else {
                let ty = cur_y as i32 + dy;
                if ty < 0 {
                    log::info!(
                        "move_focused_pane_to_adjacent_window({dir:?}): target y is negative"
                    );
                    return false;
                }
                let ty = ty as u32;
                let preferred_x = self.last_page_x_per_row.get(&ty).copied().unwrap_or(cur_x);
                pages
                    .iter()
                    .enumerate()
                    .filter(|(_, &(_, gy, ws))| gy == ty && ws == ws_id)
                    .min_by_key(|(_, &(gx, _, _))| (gx as i64 - preferred_x as i64).unsigned_abs())
                    .map(|(i, _)| i)
            }
        };
        let Some(adj_idx) = adj_idx else {
            log::info!("move_focused_pane_to_adjacent_window({dir:?}): no adjacent window");
            return false;
        };

        // Resolve focused tile and pane ID.
        let src_focused_tile = match self.windows[src_idx].focused_pane {
            Some(t) => t,
            None => {
                log::info!("move_focused_pane_to_adjacent_window({dir:?}): no focused tile");
                return false;
            }
        };
        let src_pane_id = match self.windows[src_idx].tree.tiles.get(src_focused_tile) {
            Some(Tile::Pane(id)) => *id,
            _ => {
                log::info!(
                    "move_focused_pane_to_adjacent_window({dir:?}): focused tile is not a pane"
                );
                return false;
            }
        };
        if !self.windows[src_idx].panes.contains_key(&src_pane_id) {
            log::info!(
                "move_focused_pane_to_adjacent_window({dir:?}): pane {src_pane_id} has no runtime"
            );
            return false;
        }

        // Determine what focus moves to in the source window after removal.
        let next_src_focus = self.windows[src_idx].find_next_focus(src_focused_tile);

        // Detach the tile from the source window tree.
        let extracted_pane = {
            let ctx = &mut self.windows[src_idx];
            if let Some(parent_id) = ctx.tree.tiles.parent_of(src_focused_tile) {
                if let Some(Tile::Container(parent)) = ctx.tree.tiles.get_mut(parent_id) {
                    parent.remove_child(src_focused_tile);
                }
            }
            ctx.tree.tiles.remove(src_focused_tile);
            let pane = ctx.take_pane(src_pane_id);
            ctx.focused_pane = next_src_focus;
            ctx.simplify_and_reconcile();
            pane
        };

        let Some(pane) = extracted_pane else {
            log::info!("move_focused_pane_to_adjacent_window({dir:?}): pane {src_pane_id} disappeared during extraction");
            return false;
        };

        // If source window is now empty, delete it and adjust adj_idx for the
        // removed slot.
        let adj_idx = if self.windows[src_idx].panes.is_empty() {
            let adjusted = if adj_idx > src_idx {
                adj_idx - 1
            } else {
                adj_idx
            };
            self.delete_window(src_idx);
            adjusted
        } else {
            adj_idx
        };

        // Switch active window to the destination.
        self.active_window = adj_idx;
        let new_ws_id = self.windows[adj_idx].context_id;
        let new_win_id = self.windows[adj_idx].window_id;
        self.last_page_x_per_row
            .insert(self.windows[adj_idx].grid_y, self.windows[adj_idx].grid_x);
        self.context_active_window.insert(new_ws_id, new_win_id);
        self.record_context_visit(new_win_id);

        // Insert pane into destination window at the incoming edge.
        // new_pane_first = true when entering from the left/top (pane leads).
        let new_pane_first = matches!(dir, Direction::Right | Direction::Down);
        let split_dir = if dx != 0 {
            egui_tiles::LinearDir::Horizontal
        } else {
            egui_tiles::LinearDir::Vertical
        };

        let ctx = &mut self.windows[adj_idx];
        let new_tile = ctx.tree.tiles.insert_pane(src_pane_id);
        if ctx.panes.insert(src_pane_id, pane).is_err() {
            return false;
        }

        if ctx.tree.root.is_none() {
            ctx.tree.root = Some(new_tile);
        } else if let Some(root) = ctx.tree.root {
            // If root is already a same-direction linear container, insert inline
            // to avoid unnecessary nesting (e.g. H[H[a,b], c] → H[a,b,c]).
            let inserted_inline = if let Some(Tile::Container(Container::Linear(linear))) =
                ctx.tree.tiles.get_mut(root)
            {
                if linear.dir == split_dir {
                    if new_pane_first {
                        linear.children.insert(0, new_tile);
                    } else {
                        linear.children.push(new_tile);
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };

            if !inserted_inline {
                let ordered = if new_pane_first {
                    vec![new_tile, root]
                } else {
                    vec![root, new_tile]
                };
                let container_tile = if dx != 0 {
                    ctx.tree.tiles.insert_horizontal_tile(ordered)
                } else {
                    ctx.tree.tiles.insert_vertical_tile(ordered)
                };
                ctx.tree.root = Some(container_tile);
            }
        }
        ctx.navigate_to(new_tile);
        ctx.simplify_and_reconcile();

        log::info!(
            "move_focused_pane_to_adjacent_window({:?}): pane {} moved from window index {} to {}",
            dir,
            src_pane_id,
            src_idx,
            adj_idx
        );

        true
    }

    pub(crate) fn scroll_focused_pane(&mut self, lines: i32) {
        let ctx = &mut self.windows[self.active_window];
        let Some(focused_tile) = ctx.focused_pane else {
            return;
        };
        let Some(Tile::Pane(pane_id)) = ctx.tree.tiles.get(focused_tile) else {
            return;
        };
        let pane_id = *pane_id;
        if let Some(pane) = ctx.panes.get_mut(&pane_id) {
            pane.backend.process_command(BackendCommand::Scroll(lines));
        }
    }

    /// The "Close pane?" target for the focused pane (stint 1491).
    pub(crate) fn close_confirm_target_for_focused(
        &self,
    ) -> Option<crate::app::CloseConfirmTarget> {
        self.active_focused_pane_id()
            .map(|pane| crate::app::CloseConfirmTarget {
                focus_bound: true,
                ..self.close_confirm_target_for(pane)
            })
    }

    /// `pane` with the name the dialog shows. When other panes in its window share that
    /// name, its position among them in reading order says which one closes
    /// (stint 1500).
    pub(crate) fn close_confirm_target_for(&self, pane: u64) -> crate::app::CloseConfirmTarget {
        let name = |p: &Pane| p.display_name().unwrap_or("Terminal").to_string();
        let Some(window) = self.windows.iter().find(|w| w.panes.contains_key(&pane)) else {
            return crate::app::CloseConfirmTarget {
                pane,
                label: format!("pane {pane}"),
                focus_bound: false,
            };
        };
        let label = name(&window.panes[&pane]);
        let place = |id: u64| {
            window
                .tree
                .tiles
                .find_pane(&id)
                .and_then(|tile| window.tree.tiles.rect(tile))
                .map_or((f32::INFINITY, f32::INFINITY), |rect| {
                    (rect.top(), rect.left())
                })
        };
        let mut same: Vec<(u64, (f32, f32))> = window
            .panes
            .iter()
            .filter(|(_, p)| name(p) == label)
            .map(|(&id, _)| (id, place(id)))
            .collect();
        if same.len() < 2 {
            return crate::app::CloseConfirmTarget {
                pane,
                label,
                focus_bound: false,
            };
        }
        same.sort_by(|a, b| {
            a.1 .0
                .total_cmp(&b.1 .0)
                .then(a.1 .1.total_cmp(&b.1 .1))
                .then(a.0.cmp(&b.0))
        });
        let index = same.iter().position(|(id, _)| *id == pane).unwrap_or(0) + 1;
        crate::app::CloseConfirmTarget {
            pane,
            label: format!("{label} ({index} of {})", same.len()),
            focus_bound: false,
        }
    }

    /// Close the pane named by the dialog. A Cmd+W request also requires
    /// that pane to still have focus.
    pub(crate) fn confirm_single_close(&mut self, asked: Option<crate::app::CloseConfirmTarget>) {
        let Some(target) = asked else {
            log::warn!("close_confirm: confirm with no recorded pane; nothing closed");
            return;
        };
        if self.find_pane_in_any_window(target.pane).is_none() {
            log::info!(
                "close_confirm: cancel, pane={} is already gone; nothing closed",
                target.pane
            );
            self.notice(&format!("{} was already closed", target.label));
            return;
        }
        if target.focus_bound && self.active_focused_pane_id() != Some(target.pane) {
            log::info!(
                "close_confirm: cancel, focus moved from pane={} to {:?}; nothing closed",
                target.pane,
                self.active_focused_pane_id()
            );
            self.notice(&format!("Focus moved, so {} was not closed", target.label));
            return;
        }
        log::info!("close_confirm: confirm pane={}", target.pane);
        if target.focus_bound {
            self.execute_close_pane();
        } else {
            self.close_pane_by_id(target.pane);
        }
        self.mark_workspace_dirty();
    }

    /// Execute the close-pane action (called directly when confirm_close is false,
    /// or from the confirm-close dialog when the user confirms).
    pub(crate) fn execute_close_pane(&mut self) {
        let ctx_id = self.windows[self.active_window].context_id;
        let closed_window_id = self.windows[self.active_window].window_id;
        self.windows[self.active_window].clear_zoom();
        if !self.windows[self.active_window].panes.is_empty() {
            self.close_focused();
        }
        // If the window is now empty, only delete it when there are other pages
        // in the same context (i.e. it's one of several pages). When it's the
        // sole page, keep it alive so the welcome screen renders.
        if let Some(closed_window) = self
            .windows
            .iter()
            .position(|w| w.window_id == closed_window_id)
            .filter(|&index| self.windows[index].panes.is_empty())
        {
            let pages_in_context = self
                .windows
                .iter()
                .filter(|w| w.context_id == ctx_id)
                .count();
            if pages_in_context > 1 {
                self.delete_window(closed_window);
            }
        }
        log::info!(
            "pane close: host remains running window={}",
            self.windows[self.active_window].window_id
        );
    }
}

impl PlexiApp {
    /// Cwd for a newly created pane: an explicit override wins, else the
    /// active context's root. A context is always anchored, so this always
    /// resolves; the Option signature keeps override plumbing uniform.
    pub(crate) fn resolve_new_pane_cwd(
        &self,
        cwd_override: Option<std::path::PathBuf>,
    ) -> Option<std::path::PathBuf> {
        cwd_override.or_else(|| Some(self.router.active().root.clone()))
    }

    /// CWD for the first terminal pane created from the welcome screen (empty window).
    /// Priority: context root → window launch path
    pub(crate) fn cwd_for_welcome_tab(&self) -> std::path::PathBuf {
        self.router.active().root.clone()
    }
}

#[cfg(test)]
mod close_pane_by_id_tests {
    use super::*;

    fn test_app() -> PlexiApp {
        let ctx = egui::Context::default();
        let ft = crate::platform::logging::new_frame_tick();
        PlexiApp::new_for_test(ctx, ft).0
    }

    fn window_with_pane(
        context_id: u64,
        window_id: u64,
        pane_id: u64,
        grid_y: u32,
    ) -> crate::host::context::Window {
        let mut tree = egui_tiles::Tree::empty("test_tree_wid");
        let tile = tree.tiles.insert_pane(pane_id);
        tree.root = Some(tile);
        crate::host::context::Window {
            name: "test".into(),
            path: std::env::temp_dir(),
            tree,
            panes: Default::default(),
            focused_pane: None,
            zoomed_pane: None,
            grid_x: 0,
            grid_y,
            window_id,
            context_id,
        }
    }

    fn install_tab_tree(app: &mut PlexiApp) -> (TileId, Vec<TileId>) {
        let tiles = &mut app.windows[0].tree.tiles;
        let children = vec![
            tiles.insert_pane(100),
            tiles.insert_pane(101),
            tiles.insert_pane(102),
        ];
        let tabs_tile = tiles.insert_tab_tile(children.clone());
        if let Some(Tile::Container(Container::Tabs(tabs))) =
            app.windows[0].tree.tiles.get_mut(tabs_tile)
        {
            tabs.set_active(children[1]);
        }
        app.windows[0].tree.root = Some(tabs_tile);
        app.windows[0].focused_pane = Some(children[1]);
        app.windows[0].zoomed_pane = Some(children[1]);
        (tabs_tile, children)
    }

    #[test]
    fn reorder_tab_moves_child_without_changing_active_focus_or_zoom() {
        let mut app = test_app();
        let (tabs_tile, children) = install_tab_tree(&mut app);

        assert!(app.reorder_tab(tabs_tile, 0, 2));

        let Some(Tile::Container(Container::Tabs(tabs))) = app.windows[0].tree.tiles.get(tabs_tile)
        else {
            panic!("expected tabs container");
        };
        assert_eq!(
            tabs.children,
            vec![children[1], children[2], children[0]],
            "reorder must move only the selected child tile"
        );
        assert_eq!(
            tabs.active,
            Some(children[1]),
            "active tab tile must remain the same after reorder"
        );
        assert_eq!(app.windows[0].focused_pane, Some(children[1]));
        assert_eq!(app.windows[0].zoomed_pane, Some(children[1]));
    }

    #[test]
    fn reorder_tab_rejects_invalid_indices_and_non_tabs() {
        let mut app = test_app();
        let (tabs_tile, children) = install_tab_tree(&mut app);
        assert!(!app.reorder_tab(tabs_tile, 0, 0));
        assert!(!app.reorder_tab(tabs_tile, 0, 99));
        assert!(!app.reorder_tab(children[0], 0, 1));
    }

    /// Regression guard for #917: closing the last pane in a non-active window
    /// via IPC must delete the zombie window, not leave it in self.windows[].
    #[test]
    fn close_pane_by_id_removes_zombie_non_active_window() {
        let mut h = crate::testing::HostHarness::new();
        let pane_id = h.add_test_pane();
        let pane = h.app.windows[0].take_pane(pane_id).unwrap();
        h.app.windows[0].tree = egui_tiles::Tree::empty("empty-window");
        let context_id = h.app.windows[0].context_id;
        let mut window = window_with_pane(context_id, 2, pane_id, 1);
        window.panes.insert(pane_id, pane).unwrap();
        h.app.windows.push(window);

        assert_eq!(h.app.windows.len(), 2);
        h.app.close_pane_by_id(pane_id);
        assert_eq!(
            h.app.windows.len(),
            1,
            "zombie window must be deleted after IPC close of last pane"
        );
    }

    /// Closing the last pane in the active window must select the remaining window.
    #[test]
    fn close_pane_by_id_removes_zombie_active_window() {
        let mut h = crate::testing::HostHarness::new();
        let pane_id = h.add_test_pane();
        let context_id = h.app.windows[0].context_id;
        h.app.windows.push(window_with_pane(context_id, 2, 9003, 1));

        assert_eq!(h.app.windows.len(), 2);
        assert_eq!(h.app.active_window, 0);
        h.app.close_pane_by_id(pane_id);
        assert_eq!(
            h.app.windows.len(),
            1,
            "zombie active window must be deleted after IPC close of last pane"
        );
        assert_eq!(h.app.active_window, 0);
    }

    /// Sole-page window must stay alive when its last pane closes.
    #[test]
    fn close_pane_by_id_keeps_sole_page_window_alive() {
        let mut h = crate::testing::HostHarness::new();
        let pane_id = h.add_test_pane();
        h.app.close_pane_by_id(pane_id);
        assert_eq!(h.app.windows.len(), 1);
        assert!(!h.app.windows[0].panes.contains_key(&pane_id));
    }

    fn pane_in(
        tree: &egui_tiles::Tree<plexi_host_model::model::PaneId>,
        tile: egui_tiles::TileId,
    ) -> Option<plexi_host_model::model::PaneId> {
        match tree.tiles.get(tile)? {
            Tile::Pane(id) => Some(*id),
            Tile::Container(container) => {
                container.children().find_map(|child| pane_in(tree, *child))
            }
        }
    }

    /// Focus must name a `Tile::Pane` holding `expected`. Identity is compared by
    /// pane id: a close runs `simplify`, which re-wraps panes in Tabs and re-ids
    /// the tile, so the pre-close tile id is not a stable handle.
    fn assert_focus_pane(app: &PlexiApp, expected: u64, message: &str) {
        let tree = &app.windows[0].tree;
        let tile = app.windows[0].focused_pane.expect(message);
        assert!(
            matches!(tree.tiles.get(tile), Some(Tile::Pane(_))),
            "{message}: focus must be a pane tile"
        );
        assert_eq!(
            pane_in(tree, tile),
            Some(expected),
            "{message}"
        );
    }

    /// Closing the active tab of a background tab container must not steal focus.
    /// Regression guard for #1547 (Gemini-identified edge case).
    #[test]
    fn close_background_active_tab_does_not_steal_focus() {
        let mut h = crate::testing::HostHarness::new();
        let focused_id = h.add_test_pane();
        let bg_active_id = h.add_test_pane();
        let bg_inactive_id = h.add_test_pane();
        let app = &mut h.app;
        let tile_focused = app.windows[0].tree.tiles.find_pane(&focused_id).unwrap();
        let tile_bg_active = app.windows[0].tree.tiles.find_pane(&bg_active_id).unwrap();
        let tile_bg_inactive = app.windows[0]
            .tree
            .tiles
            .find_pane(&bg_inactive_id)
            .unwrap();

        let tabs_tile = app.windows[0]
            .tree
            .tiles
            .insert_tab_tile(vec![tile_bg_active, tile_bg_inactive]);
        if let Some(egui_tiles::Tile::Container(egui_tiles::Container::Tabs(tabs))) =
            app.windows[0].tree.tiles.get_mut(tabs_tile)
        {
            tabs.set_active(tile_bg_active);
        }

        let container_tile = app.windows[0]
            .tree
            .tiles
            .insert_horizontal_tile(vec![tile_focused, tabs_tile]);
        app.windows[0].tree.root = Some(container_tile);
        app.windows[0].focused_pane = Some(tile_focused);

        app.close_pane_by_id(bg_active_id);
        assert!(!app.windows[0].panes.contains_key(&bg_active_id));

        assert_focus_pane(
            app,
            focused_id,
            "focus must remain on the focused pane after closing a background active tab",
        );
    }

    /// Closing a background pane must not steal focus from the currently focused pane.
    /// Regression guard for #1547.
    #[test]
    fn close_background_pane_does_not_steal_focus() {
        let mut h = crate::testing::HostHarness::new();
        let focused_id = h.add_test_pane();
        let bg_id = h.add_test_pane();
        let extra_id = h.add_test_pane();
        let app = &mut h.app;
        let tile_focused = app.windows[0].tree.tiles.find_pane(&focused_id).unwrap();
        let tile_bg = app.windows[0].tree.tiles.find_pane(&bg_id).unwrap();
        let tile_extra = app.windows[0].tree.tiles.find_pane(&extra_id).unwrap();

        let container_tile = app.windows[0].tree.tiles.insert_horizontal_tile(vec![
            tile_focused,
            tile_bg,
            tile_extra,
        ]);
        app.windows[0].tree.root = Some(container_tile);
        app.windows[0].focused_pane = Some(tile_focused);

        // Close the non-focused background pane.
        app.close_pane_by_id(bg_id);
        assert!(!app.windows[0].panes.contains_key(&bg_id));

        assert_focus_pane(
            app,
            focused_id,
            "focus must remain on the originally-focused pane after closing a background pane",
        );
    }

    /// Closing a background pane while another pane is zoomed must not corrupt zoom state.
    /// Regression guard for #1547 (cmd+Enter fullscreen bug).
    #[test]
    fn close_background_pane_preserves_zoom() {
        let mut h = crate::testing::HostHarness::new();
        let zoomed_id = h.add_test_pane();
        let bg_id = h.add_test_pane();
        let app = &mut h.app;
        let tile_zoomed = app.windows[0].tree.tiles.find_pane(&zoomed_id).unwrap();
        let tile_bg = app.windows[0].tree.tiles.find_pane(&bg_id).unwrap();

        let container_tile = app.windows[0]
            .tree
            .tiles
            .insert_horizontal_tile(vec![tile_zoomed, tile_bg]);
        app.windows[0].tree.root = Some(container_tile);
        app.windows[0].focused_pane = Some(tile_zoomed);
        app.windows[0].zoomed_pane = Some(tile_zoomed);

        // Close the background (non-zoomed) pane.
        app.close_pane_by_id(bg_id);
        assert!(!app.windows[0].panes.contains_key(&bg_id));

        assert_focus_pane(app, zoomed_id, "focus must remain on the zoomed pane");
        let zoom = app.windows[0]
            .zoomed_pane
            .expect("zoom must remain after closing a background pane");
        assert_eq!(
            pane_in(&app.windows[0].tree, zoom),
            Some(zoomed_id),
            "zoom must remain on the originally-zoomed pane after closing a background pane",
        );
        assert_eq!(
            app.windows[0].focused_pane,
            Some(zoom),
            "focus and zoom name the same tile"
        );
    }

    /// Stint 1251 fixture: window 0 is `[D | Tabs[A, B, C]]` with tab
    /// `focused_idx` active and focused. `history` names the panes pushed onto
    /// the focus history, oldest first. Returns `(d, [a, b, c])`.
    fn tab_close_fixture(
        h: &mut crate::testing::HostHarness,
        focused_idx: usize,
        history: impl Fn(PaneId, [PaneId; 3]) -> Vec<PaneId>,
    ) -> (PaneId, [PaneId; 3]) {
        let d = h.add_test_pane();
        let tabs = [h.add_test_pane(), h.add_test_pane(), h.add_test_pane()];
        let window = &mut h.app.windows[0];
        let tile_of = |window: &crate::host::context::Window, pane: PaneId| {
            window
                .tree
                .tiles
                .find_pane(&pane)
                .expect("fixture pane tile")
        };
        let d_tile = tile_of(&*window, d);
        let tab_tiles: Vec<TileId> = tabs.iter().map(|pane| tile_of(&*window, *pane)).collect();
        let tabs_tile = window.tree.tiles.insert_tab_tile(tab_tiles.clone());
        if let Some(Tile::Container(Container::Tabs(container))) =
            window.tree.tiles.get_mut(tabs_tile)
        {
            container.set_active(tab_tiles[focused_idx]);
        }
        let root = window
            .tree
            .tiles
            .insert_horizontal_tile(vec![d_tile, tabs_tile]);
        window.tree.root = Some(root);
        window.focused_pane = Some(tab_tiles[focused_idx]);
        let window_id = window.window_id;
        for pane in history(d, tabs) {
            let tile = tile_of(&h.app.windows[0], pane);
            h.app.pane_focus_history.push((window_id, tile));
        }
        (d, tabs)
    }

    /// The tab bar's active tab after a close must hold `expected`, and focus
    /// must be on that same pane.
    fn assert_active_tab_is_focused(app: &PlexiApp, expected: PaneId, message: &str) {
        assert_focus_pane(app, expected, message);
        let window = &app.windows[0];
        let tile = window
            .tree
            .tiles
            .find_pane(&expected)
            .expect("expected pane stays in the tree");
        let (tabs_id, child) = window
            .find_ancestor_tabs(tile)
            .expect("expected pane stays inside a tab group");
        let Some(Tile::Container(Container::Tabs(tabs))) = window.tree.tiles.get(tabs_id) else {
            panic!("{message}: ancestor is not a Tabs container");
        };
        assert_eq!(
            tabs.active,
            Some(child),
            "{message}: the tab bar must show the focused pane"
        );
    }

    /// Stint 1251: closing the focused first tab focuses the next tab even
    /// when the newest focus-history entry is a visible pane outside the group.
    #[test]
    fn close_focused_first_tab_focuses_next_tab_over_history() {
        let mut h = crate::testing::HostHarness::new();
        let (_d, [a, b, _c]) = tab_close_fixture(&mut h, 0, |d, _| vec![d]);
        h.app.close_pane_by_id(a);
        assert_active_tab_is_focused(&h.app, b, "closing tab A must focus tab B, not pane D");
    }

    /// Stint 1251: closing the focused middle tab focuses the tab after it.
    #[test]
    fn close_focused_middle_tab_focuses_next_tab_over_history() {
        let mut h = crate::testing::HostHarness::new();
        let (_d, [_a, b, c]) = tab_close_fixture(&mut h, 1, |d, _| vec![d]);
        h.app.close_pane_by_id(b);
        assert_active_tab_is_focused(&h.app, c, "closing tab B must focus tab C, not pane D");
    }

    /// Stint 1251: closing the focused last tab focuses the previous tab.
    #[test]
    fn close_focused_last_tab_focuses_previous_tab_over_history() {
        let mut h = crate::testing::HostHarness::new();
        let (_d, [_a, b, c]) = tab_close_fixture(&mut h, 2, |d, _| vec![d]);
        h.app.close_pane_by_id(c);
        assert_active_tab_is_focused(&h.app, b, "closing tab C must focus tab B, not pane D");
    }

    /// Stint 1251: a history entry naming another (inactive) tab of the same
    /// group does not override the tab the tab bar activates.
    #[test]
    fn close_focused_tab_ignores_history_entry_for_sibling_tab() {
        let mut h = crate::testing::HostHarness::new();
        let (_d, [a, b, _c]) = tab_close_fixture(&mut h, 0, |_, [_, _, c]| vec![c]);
        h.app.close_pane_by_id(a);
        assert_active_tab_is_focused(&h.app, b, "closing tab A must focus tab B, not tab C");
    }
}

#[cfg(test)]
mod swap_tests {
    use super::*;

    fn test_app() -> PlexiApp {
        let ctx = egui::Context::default();
        let ft = crate::platform::logging::new_frame_tick();
        PlexiApp::new_for_test(ctx, ft).0
    }

    #[test]
    fn swap_pane_no_focus_returns_no_focus() {
        let mut app = test_app();
        assert!(matches!(
            app.swap_pane(Direction::Right),
            SwapResult::NoFocus
        ));
    }

    #[test]
    fn swap_pane_at_boundary_with_single_pane() {
        let mut h = crate::testing::HostHarness::new();
        let pane = h.add_test_pane();
        h.focus_pane(pane);
        assert!(matches!(
            h.app.swap_pane(Direction::Right),
            SwapResult::AtBoundary
        ));
    }
}

#[cfg(test)]
mod send_pane_tests {
    use super::*;

    fn test_app() -> PlexiApp {
        let ctx = egui::Context::default();
        let ft = crate::platform::logging::new_frame_tick();
        PlexiApp::new_for_test(ctx, ft).0
    }

    #[test]
    fn send_pane_no_focus_returns_no_focus() {
        let mut app = test_app();
        assert!(matches!(
            app.send_pane(Direction::Right),
            SwapResult::NoFocus
        ));
    }

    #[test]
    fn send_pane_at_boundary_with_single_pane() {
        let mut app = test_app();
        let tile = app.windows[0].tree.tiles.insert_pane(1u64);
        app.windows[0].focused_pane = Some(tile);
        // No neighbors (rects unset = Rect::ZERO, geometric search returns None)
        assert!(matches!(
            app.send_pane(Direction::Right),
            SwapResult::AtBoundary
        ));
    }
}

#[cfg(test)]
mod insert_split_tile_tests {
    use super::insert_split_tile;
    use egui_tiles::{Container, LinearDir, Tile, Tiles, Tree};

    #[test]
    fn column_split_stays_inside_tab_wrapped_vertical_stack() {
        let mut tiles = Tiles::default();
        let first = tiles.insert_pane(1);
        let focused = tiles.insert_pane(2);
        let first_tab = tiles.insert_tab_tile(vec![first]);
        let focused_tab = tiles.insert_tab_tile(vec![focused]);
        let stack = tiles.insert_vertical_tile(vec![first_tab, focused_tab]);
        let mut tree = Tree::new("split-stack", stack, tiles);
        let new_tile = insert_split_tile(
            &mut tree,
            Some(focused),
            3,
            true,
            false,
        );
        match tree.tiles.get(tree.root().unwrap()).unwrap() {
            Tile::Container(Container::Linear(linear)) => {
                assert_eq!(linear.dir, LinearDir::Vertical);
                assert_eq!(linear.children[0], first_tab);
                let Some(Tile::Container(Container::Linear(pair))) =
                    tree.tiles.get(linear.children[1])
                else {
                    panic!("nested pair")
                };
                assert_eq!(pair.dir, LinearDir::Horizontal);
                assert_eq!(pair.children, vec![focused_tab, new_tile]);
            }
            other => panic!("expected horizontal columns, got {other:?}"),
        }
        assert_eq!(tree.tiles.parent_of(focused), Some(focused_tab));
        assert_ne!(tree.tiles.parent_of(focused_tab), Some(stack));
    }

    #[test]
    fn stack_split_keeps_tab_wrapper_intact() {
        let mut tiles = Tiles::default();
        let focused = tiles.insert_pane(1);
        let tabs = tiles.insert_tab_tile(vec![focused]);
        let mut tree = Tree::new("split-tab", tabs, tiles);
        let new_tile = insert_split_tile(
            &mut tree,
            Some(focused),
            2,
            false,
            false,
        );
        match tree.tiles.get(tree.root().unwrap()).unwrap() {
            Tile::Container(Container::Linear(linear)) => {
                assert_eq!(linear.dir, LinearDir::Vertical);
                assert_eq!(linear.children, vec![tabs, new_tile]);
            }
            other => panic!("expected vertical stack, got {other:?}"),
        }
        assert_eq!(tree.tiles.parent_of(focused), Some(tabs));
    }

    #[test]
    fn root_container_inserts_in_place() {
        for first in [false, true] {
            let mut tiles = Tiles::default();
            let left = tiles.insert_pane(1);
            let right = tiles.insert_pane(2);
            let root = tiles.insert_horizontal_tile(vec![left, right]);
            let mut tree = Tree::new("split-root", root, tiles);
            let new_tile = insert_split_tile(
                &mut tree,
                None,
                3,
                true,
                first,
            );
            assert_eq!(tree.root(), Some(root));
            match tree.tiles.get(root).unwrap() {
                Tile::Container(Container::Linear(linear)) => {
                    assert_eq!(
                        linear.children,
                        if first {
                            vec![new_tile, left, right]
                        } else {
                            vec![left, right, new_tile]
                        }
                    );
                }
                other => panic!("expected horizontal columns, got {other:?}"),
            }
        }
    }
}

