//! Shared desktop and CLI handlers for host actions.
use super::{EdgePulse, PaneSwapAnim, PlexiApp};
use crate::host::keys::Direction;

impl PlexiApp {
    pub(crate) fn toggle_pane_zoom(&mut self) {
        self.toggle_columns_pane_zoom();
    }

    pub(crate) fn swap_pane_action(&mut self, dir: Direction) {
        log::info!("pane_swap: direction={dir:?}");
        match self.swap_pane(dir) {
            crate::pane_ops::SwapResult::Swapped { rect_a, rect_b, .. } => {
                let now = std::time::Instant::now();
                self.pane_anims = vec![
                    PaneSwapAnim {
                        from: rect_a,
                        to: rect_b,
                        started_at: now,
                    },
                    PaneSwapAnim {
                        from: rect_b,
                        to: rect_a,
                        started_at: now,
                    },
                ];
                self.ctx.request_repaint();
            }
            crate::pane_ops::SwapResult::AtBoundary => {
                let ctx_id = self.windows[self.active_window].context_id;
                let in_strip = self.active_focused_pane_id().is_some_and(|pane| {
                    self.host.strip(ctx_id).is_some_and(|strip| strip.contains_pane(pane))
                });
                let moved = match dir {
                    crate::host::keys::Direction::Down => {
                        self.move_focused_pane_to_row_boundary(true)
                    }
                    crate::host::keys::Direction::Up => {
                        self.move_focused_pane_to_row_boundary(false)
                    }
                    _ if !in_strip => self.move_focused_pane_to_adjacent_window(dir),
                    _ => {
                        log::info!("pane_swap: horizontal strip boundary direction={dir:?}");
                        false
                    }
                };
                if moved {
                    self.ctx.request_repaint();
                } else if let Some(focused) = self.windows[self.active_window].focused_pane {
                    self.edge_pulse = Some(EdgePulse {
                        tile: focused,
                        dir,
                        started_at: std::time::Instant::now(),
                    });
                    self.ctx.request_repaint();
                }
            }
            crate::pane_ops::SwapResult::NoFocus => {}
        }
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
