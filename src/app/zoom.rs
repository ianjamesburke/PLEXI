//! Which pane has focus: remembering it per context, moving it, and filling
//! the window with it.

use crate::app::PlexiApp;
use crate::host::keys::Direction;
use plexi_host_model::model::PaneId;

impl PlexiApp {
    /// Remember the focused pane as the one to return to in this context.
    pub(crate) fn record_focused_pane_memory(&mut self) {
        if let Some(pane_id) = self.active_focused_pane_id() {
            let context_id = self.router.active().context_id;
            self.context_last_pane.insert(context_id, pane_id);
        }
    }

    /// True when `pane_id` is the focused, visible pane and no dialog is open.
    pub(crate) fn pane_qualifies_for_input(&self, pane_id: PaneId) -> bool {
        self.overlay_surface().is_none()
            && self.active_focused_pane_id() == Some(pane_id)
            && self.windows.get(self.active_window).is_some_and(|window| {
                window.panes.contains_key(&pane_id)
                    && window
                        .tree
                        .tiles
                        .find_pane(&pane_id)
                        .is_some_and(|tile| window.tree.active_tiles().contains(&tile))
            })
    }

    /// Move focus in `dir`. At an edge nothing moves.
    pub(crate) fn navigate_columns_strip(&mut self, dir: Direction) -> bool {
        let moved = self.navigate(dir);
        if moved {
            self.record_focused_pane_memory();
        }
        moved
    }

    /// Fill the window with the focused pane, or go back to the layout. A
    /// window with one pane has nothing to zoom.
    pub(crate) fn toggle_pane_zoom(&mut self) {
        let window = &mut self.windows[self.active_window];
        if window.zoomed_pane.is_some() {
            window.clear_zoom();
        } else if let Some(focused) = window.focused_pane.filter(|_| window.panes.len() > 1) {
            window.zoom_to(focused);
        }
        log::info!("zoom: window={} zoomed={:?}", window.window_id, window.zoomed_pane);
    }
}
