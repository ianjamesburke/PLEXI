//! Shared desktop and CLI handlers for host actions.
use super::{EdgePulse, PaneSwapAnim, PlexiApp};
use crate::host::keys::Direction;
use crate::pane_ops::SwapResult;

impl PlexiApp {
    /// Swap the focused pane with its neighbour in `dir`; at the edge, move it
    /// to the next page.
    pub(crate) fn swap_pane_action(&mut self, dir: Direction) {
        log::info!("pane_swap: direction={dir:?}");
        let result = self.swap_pane(dir);
        self.finish_pane_move(result, dir, |app| match dir {
            Direction::Down => app.move_focused_pane_to_row_boundary(true),
            Direction::Up => app.move_focused_pane_to_row_boundary(false),
            _ => app.move_focused_pane_to_adjacent_window(dir),
        });
    }

    /// Send the focused pane in `dir` and keep focus where it was.
    pub(crate) fn send_pane_action(&mut self, dir: Direction) {
        log::info!("pane_send: direction={dir:?}");
        let result = self.send_pane(dir);
        self.finish_pane_move(result, dir, |app| {
            matches!(dir, Direction::Left | Direction::Right)
                && app.send_pane_to_adjacent_window(dir)
        });
    }

    fn finish_pane_move(
        &mut self,
        result: SwapResult,
        dir: Direction,
        at_boundary: impl FnOnce(&mut Self) -> bool,
    ) {
        let started_at = std::time::Instant::now();
        match result {
            SwapResult::Swapped { rect_a, rect_b } => {
                self.pane_anims = [(rect_a, rect_b), (rect_b, rect_a)]
                    .map(|(from, to)| PaneSwapAnim { from, to, started_at })
                    .into();
                self.mark_workspace_dirty();
            }
            SwapResult::AtBoundary => {
                if at_boundary(self) {
                    self.mark_workspace_dirty();
                } else if let Some(tile) = self.windows[self.active_window].focused_pane {
                    self.edge_pulse = Some(EdgePulse { tile, dir, started_at });
                }
            }
            SwapResult::NoFocus => return,
        }
        self.ctx.request_repaint();
    }

    /// The Close context shortcut: closes an empty context at once, and asks
    /// the person to confirm one that still holds panes.
    pub(crate) fn close_context_action(&mut self, context_id: u64) -> Result<bool, String> {
        let idx = self.closable_context_index(context_id)?;
        let state = self.build_context_close_state(context_id);
        let confirm = self.config.confirm_context_close.unwrap_or(true);
        if state.items.is_empty() || !confirm {
            log::info!("close_context: closing ctx={context_id} idx={idx}");
            self.delete_context(idx);
            self.mark_workspace_dirty();
            Ok(false)
        } else {
            log::info!("close_context: ctx={context_id} awaiting confirmation");
            self.pending_context_close = Some(state);
            Ok(true)
        }
    }

    /// `plexi context close` (stint 1978): closes an empty context. One that
    /// still holds panes is refused, never confirmed: a destructive dialog
    /// acts on the first press, so only the person's own action may open it.
    pub(crate) fn close_context_for_cli(&mut self, context_id: u64) -> Result<(), String> {
        let idx = self.closable_context_index(context_id)?;
        let state = self.build_context_close_state(context_id);
        if !state.items.is_empty() {
            log::info!(
                "close_context: refused ctx={context_id} from the CLI, it holds {} panes",
                state.items.len()
            );
            return Err(format!(
                "context {context_id} still holds {} panes; the CLI never closes a context with panes. Ask the person to close it in Plexi with the Close context key or the command palette",
                state.items.len()
            ));
        }
        log::info!("close_context: closing ctx={context_id} idx={idx} from the CLI");
        self.delete_context(idx);
        self.mark_workspace_dirty();
        Ok(())
    }

    fn closable_context_index(&self, context_id: u64) -> Result<usize, String> {
        let idx = self
            .router
            .position(|c| c.context_id == context_id)
            .ok_or_else(|| format!("context {context_id} not found"))?;
        if self.router.len() <= 1 {
            log::info!("close_context: refusing to close only context ctx={context_id}");
            return Err("cannot close the last context".into());
        }
        Ok(idx)
    }
}
