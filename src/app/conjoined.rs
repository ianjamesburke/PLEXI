//! A parent remains in its owning context while its child context pins a live view.
use super::PlexiApp;
use crate::agent::fleet::AgentRow;
use plexi_protocol::FleetFilter;
use std::collections::HashMap;

impl PlexiApp {
    /// Drop conjoined links a saved workspace would reject: the child context
    /// is gone, or its parent pane no longer lives in the child's parent
    /// context (closed, moved or wrapped). The child stays an ordinary
    /// subcontext with its panes. Runs every frame and before every save.
    pub(crate) fn prune_conjoined_contexts(&mut self) {
        let stale: Vec<u64> = self
            .conjoined_contexts
            .iter()
            .filter(|(child, parent_pane)| {
                let parent_context = self
                    .router
                    .iter()
                    .find(|c| c.context_id == **child)
                    .and_then(|c| c.parent_id);
                !self.windows.iter().any(|w| {
                    Some(w.context_id) == parent_context && w.panes.contains_key(*parent_pane)
                })
            })
            .map(|(child, _)| *child)
            .collect();
        for child in stale {
            let parent = self.conjoined_contexts.remove(&child);
            let cause = if self.router.iter().any(|c| c.context_id == child) {
                "the parent left its context"
            } else {
                "the child context closed with its last child"
            };
            log::info!("conjoined: unlinked context={child} from parent pane {parent:?}; {cause}");
        }
    }

    /// `parent` is leaving window `win_idx` (closing or moving). Each child
    /// context it owns becomes an ordinary subcontext with a portal beside
    /// `beside`, so its running children stay reachable. Call before the
    /// parent leaves when `beside` is the parent itself, so the portal takes
    /// its place.
    pub(crate) fn rehome_agent_children(&mut self, parent: u64, win_idx: usize, beside: u64) {
        let mut children: Vec<u64> = self
            .conjoined_contexts
            .iter()
            .filter(|(_, p)| **p == parent)
            .map(|(child, _)| *child)
            .collect();
        if children.is_empty() {
            return;
        }
        children.sort_unstable();
        for child in children {
            self.conjoined_contexts.remove(&child);
            match self.link_portal_beside(win_idx, Some(beside), child) {
                Ok(portal) => log::info!(
                    "conjoined: re-homed context={child} parent pane={parent} portal={portal}"
                ),
                Err(error) => log::error!(
                    "conjoined: re-homing context={child} parent pane={parent} failed: {error}"
                ),
            }
        }
        let context_id = self.windows[win_idx].context_id;
        self.ensure_authoritative_strip(context_id);
        self.mark_workspace_dirty();
    }

    /// Lineage for the displayed tiles, resolved before the renderer borrows its window.
    pub(crate) fn pane_lineage(&self) -> HashMap<u64, String> {
        let win = &self.windows[self.active_window];
        let pane_parent_name = |parent: u64| {
            self.windows
                .iter()
                .find_map(|w| w.panes.get(&parent))
                .and_then(|p| match p {
                    crate::host::pane::Pane::Terminal(t) => t.name.clone(),
                    crate::host::pane::Pane::View(a) => Some(a.name.clone()),
                    crate::host::pane::Pane::Portal(_) => None,
                })
                .unwrap_or_else(|| parent.to_string())
        };
        win.panes
            .iter()
            .filter_map(|(&id, pane)| {
                let context_id = pane.portal_target().unwrap_or(win.context_id);
                let parent_context = self
                    .router
                    .iter()
                    .find(|c| c.context_id == context_id)?
                    .parent_id?;
                let parent = pane
                    .as_terminal()
                    .and_then(|t| t.parent_pane_id)
                    .or_else(|| self.conjoined_contexts.get(&context_id).copied())
                    .or_else(|| {
                        pane.portal_target().and_then(|target| {
                            let mut parents = self
                                .windows
                                .iter()
                                .filter(|w| w.context_id == target)
                                .flat_map(|w| w.panes.values())
                                .filter_map(|p| p.as_terminal()?.parent_pane_id);
                            let first = parents.next()?;
                            parents.all(|parent| parent == first).then_some(first)
                        })
                    });
                let label = if let Some(parent) = parent {
                    pane_parent_name(parent)
                } else {
                    self.router
                        .iter()
                        .find(|c| c.context_id == parent_context)
                        .map(|c| c.name.to_string())
                        .unwrap_or_else(|| parent_context.to_string())
                };
                Some((id, label))
            })
            .collect()
    }

    pub(crate) fn conjoined_parent(&self) -> Option<u64> {
        self.conjoined_contexts
            .get(&self.windows[self.active_window].context_id)
            .copied()
            .filter(|id| self.find_pane_in_any_window(*id).is_some())
    }

    pub(crate) fn visible_pane_rect(&self, pane_id: u64) -> Option<egui::Rect> {
        if self.conjoined_parent() == Some(pane_id) {
            if let Some((id, rect)) = self.conjoined_parent_rect {
                if id == pane_id {
                    return Some(rect);
                }
            }
        }
        let (win, tile) = self.find_pane_in_any_window(pane_id)?;
        self.windows[win].tree.tiles.rect(tile)
    }

    pub(crate) fn child_agent_strips(&self) -> HashMap<u64, Vec<AgentRow>> {
        let mut strips: HashMap<u64, Vec<AgentRow>> = HashMap::new();
        for row in self
            .agents_view(FleetFilter::All)
            .tasks
            .into_iter()
            .flat_map(|t| t.rows)
        {
            if let Some(parent) = row.parent_pane_id {
                strips.entry(parent).or_default().push(row);
            }
        }
        strips
    }

    pub(crate) fn dive_into_agent_children(&mut self, parent: u64) -> bool {
        let Some(ctx_id) = self.conjoined_contexts.iter().find_map(|(&ctx, &id)| {
            (id == parent
                && self
                    .windows
                    .iter()
                    .any(|w| w.context_id == ctx && !w.panes.is_empty()))
            .then_some(ctx)
        }) else {
            return false;
        };
        let Some(index) = self.router.position(|c| c.context_id == ctx_id) else {
            return false;
        };
        if self.router.active().context_id != ctx_id {
            let win = &self.windows[self.active_window];
            self.router
                .push_depth(win.context_id, win.window_id, win.focused_pane);
            self.switch_workspace(index);
        }
        self.conjoined_parent_focus = Some(parent);
        log::info!("agent_conjoined: dive parent={parent} context={ctx_id}");
        true
    }

    pub(crate) fn render_conjoined_parent(
        &mut self,
        ui: &mut egui::Ui,
        input: &mut Option<crate::render::terminal_pane::TerminalInput>,
    ) -> Option<egui::Rect> {
        let parent = self.conjoined_parent()?;
        let (window, tile) = self.find_pane_in_any_window(parent)?;
        if window == self.active_window {
            return None;
        }
        let rect = ui.max_rect();
        let gap = self.config.pane_gap.unwrap_or(4.0).clamp(0.0, 20.0);
        let split = rect.left() + rect.width() * 0.35;
        let left = egui::Rect::from_min_max(rect.min, egui::pos2(split - gap / 2.0, rect.bottom()));
        self.conjoined_parent_rect = Some((parent, left));
        let right = egui::Rect::from_min_max(egui::pos2(split + gap / 2.0, rect.top()), rect.max);
        if ui.input(|i| i.pointer.any_pressed()) && ui.rect_contains_pointer(left) {
            self.conjoined_parent_focus = Some(parent);
        }
        let focused = self.visual_owner_pane() == Some(parent);
        let pane_input = if focused {
            input.take().unwrap_or_default()
        } else {
            Default::default()
        };
        let names = self.windows[window]
            .panes
            .iter()
            .filter_map(|(&id, p)| p.as_terminal()?.name.clone().map(|n| (id, n)))
            .collect();
        let root = self
            .router
            .iter()
            .find(|c| c.context_id == self.windows[window].context_id)
            .map(|c| c.root.clone())
            .unwrap_or_default();
        let approval_wait = self
            .attention_queue
            .approval_wait_for_pane(parent)
            .map(|bar| (bar.id.clone(), bar.summary.clone()));
        let pane = self.windows[window].panes.get_mut(&parent);
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt(("conjoined-parent", parent))
                .max_rect(left),
            |ui| {
                ui.set_clip_rect(left);
                if let Some(pane) = pane {
                    if let Some(terminal) = pane.as_terminal_mut() {
                        crate::render::terminal_pane::render(
                            ui,
                            terminal,
                            tile,
                            &parent,
                            focused,
                            &self.theme,
                            &self.colors,
                            &names,
                            &HashMap::new(),
                            &HashMap::new(),
                            &HashMap::new(),
                            Some(&root),
                            self.config.pane_title_font_size.unwrap_or(12.0),
                            pane_input,
                            self.resize_clock.now(),
                        );
                    } else if let Some(app) = pane.as_view_mut() {
                        crate::render::view_pane::render(
                            ui,
                            app,
                            &self.colors,
                            false,
                            None,
                            &root,
                            self.synthetic_input_frame,
                            approval_wait.as_ref(),
                        );
                    }
                }
            },
        );
        let radius = crate::ui::style::pane_radius(self.config.pane_corner_radius, left);
        crate::ui::style::mask_pane_corners(ui.painter(), left, radius, self.colors.bg_darkest);
        if let Some(color) = self.windows[window]
            .panes
            .get(&parent)
            .and_then(|pane| crate::ui::activity::pane_state_color(pane, &self.colors))
        {
            crate::ui::style::paint_pane_state_ring(ui.painter(), left, radius, focused, color);
        }
        if focused {
            ui.painter().rect_stroke(
                left,
                radius,
                egui::Stroke::new(crate::ui::style::PANE_FOCUS_WIDTH, self.colors.accent),
                egui::StrokeKind::Inside,
            );
        }
        Some(right)
    }
}
