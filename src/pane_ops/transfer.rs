//! Moving one existing pane between contexts.

use crate::app::PlexiApp;

impl PlexiApp {
    /// Move `pane_id` into `context_id`, an existing direct child of the
    /// pane's own context, as a new column at the end of the child's active
    /// page. The whole request is validated before anything changes. Returns
    /// the destination's display name, or the reason nothing moved.
    pub(crate) fn move_pane_into_child_context(
        &mut self,
        pane_id: u64,
        context_id: u64,
    ) -> Result<String, String> {
        let moved = self.move_pane_checked(pane_id, context_id);
        match &moved {
            Ok(name) => {
                log::info!("move_pane: pane={pane_id} destination={context_id} ({name}) moved")
            }
            Err(reason) => {
                log::info!("move_pane: refused pane={pane_id} target={context_id}: {reason}")
            }
        }
        moved
    }

    fn move_pane_checked(&mut self, pane_id: u64, context_id: u64) -> Result<String, String> {
        let source_idx = self
            .windows
            .iter()
            .position(|w| w.panes.contains_key(&pane_id))
            .ok_or_else(|| format!("pane {pane_id} not found"))?;
        let source = self.windows[source_idx].context_id;
        if self.windows[source_idx].panes[&pane_id]
            .as_portal()
            .is_some()
        {
            return Err(format!(
                "pane {pane_id} is a portal; portals cannot be moved"
            ));
        }
        let destination = self
            .router
            .iter()
            .find(|c| c.context_id == context_id)
            .ok_or_else(|| format!("context {context_id} not found"))?;
        if destination.parent_id != Some(source) {
            return Err(format!(
                "context {context_id} ({}) is not a direct child of context {source}, which holds pane {pane_id}",
                destination.name.displayed()
            ));
        }
        let name = destination.name.displayed().to_string();
        let non_portal_panes = self
            .windows
            .iter()
            .filter(|w| w.context_id == source)
            .flat_map(|w| w.panes.values())
            .filter(|p| p.as_portal().is_none())
            .count();
        if non_portal_panes <= 1 {
            return Err(format!(
                "pane {pane_id} is the last pane in context {source}; moving it would leave only portals"
            ));
        }
        if let Some((child, _)) = self.conjoined_contexts.iter().find(|(_, p)| **p == pane_id) {
            return Err(format!(
                "pane {pane_id} is the parent of conjoined context {child}; it cannot move"
            ));
        }
        let tile = self.windows[source_idx]
            .tree
            .tiles
            .find_pane(&pane_id)
            .ok_or_else(|| format!("pane {pane_id} has no tile in its window"))?;
        let dest_idx = self
            .primary_window_id(context_id)
            .and_then(|id| self.windows.iter().position(|w| w.window_id == id))
            .ok_or_else(|| format!("context {context_id} has no page to receive pane {pane_id}"))?;

        if self.windows[dest_idx].panes.contains_key(&pane_id) {
            return Err(format!(
                "pane {pane_id} id is already taken in context {context_id}"
            ));
        }

        // Past this point nothing refuses: `unlink_pane_tile` checks before it
        // changes anything, and the destination slot was just found vacant.
        crate::app::attention_queue::retire_requester_approvals(self, &[pane_id], None);
        let Some(unlinked) = self.unlink_pane_tile(source_idx, tile) else {
            return Err(format!("pane {pane_id} has no runtime in its window"));
        };
        let window_id = self.windows[source_idx].window_id;
        if self
            .host
            .pane_selection(window_id)
            .is_some_and(|s| s.panes.contains(&pane_id))
        {
            self.host.clear_pane_selection(window_id);
        }
        if let Some(focus) = self.windows[source_idx]
            .focused_pane
            .filter(|_| unlinked.refocused)
        {
            self.record_close_focus_column(source_idx, focus);
        }
        let dest = &mut self.windows[dest_idx];
        dest.adopt_panes(unlinked.pane.into_iter().map(|p| (pane_id, p)).collect());
        let share =
            crate::host::command::ShareRatio::new(1.0, 1.0).expect("1:1 is a valid ShareRatio");
        let new_tile =
            super::layout::insert_split_tile(&mut dest.tree, None, pane_id, true, share, false);
        if dest.focused_pane.is_none() {
            dest.focused_pane = Some(new_tile);
        }
        // A zoomed page would hide the pane that just arrived.
        dest.clear_zoom();
        dest.simplify_and_reconcile();

        // The close path's page rule: an emptied page goes when others remain.
        let pages = self
            .windows
            .iter()
            .filter(|w| w.context_id == source)
            .count();
        if self.windows[source_idx].panes.is_empty() && pages > 1 {
            self.delete_window(source_idx);
        }
        self.ensure_authoritative_strip(source);
        self.ensure_authoritative_strip(context_id);
        self.rescope_moved_panes();
        self.retire_directed_pipes_moved();
        self.mark_workspace_dirty();
        Ok(name)
    }
}
