//! The sidebar: the contexts, the parked ones below them, and dragging one to
//! another place.

use crate::host::context::WindowMenuAction;
use crate::ui::button;
use crate::ui::list::ListDropdownHeader;
use crate::ui::sidebar_row::{DotGroup, PaneDot, SidebarAction, SidebarRow};
use crate::workspace::router::ContextMove;
use egui::{Align, Layout, Rect, RichText, Stroke};
use egui_tiles::Tile;

use crate::app::PlexiApp;

fn drop_slot_from_rects(rects: &[Rect], mouse_y: f32) -> usize {
    for (i, rect) in rects.iter().enumerate() {
        if mouse_y <= rect.center().y {
            return i;
        }
    }
    rects.len()
}

/// Where a dragged context will land when released: which section (active vs.
/// parked) and the slot within that section's display list. A drop fully
/// determines both the context's `parked` flag and its order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct SidebarDrop {
    parked: bool,
    slot: usize,
}

/// Resolve a dragged context against the current pointer position. The Parked
/// header acts as the boundary: anything at or below it targets the parked
/// section, anything above targets the active section. Within a section the
/// slot is the insertion index between rows. Returns `None` when the drop would
/// leave the context exactly where it already is (a no-op).
///
/// `src_parked`/`src_slot` describe the dragged context's current position so
/// same-section no-op drops (onto its own row edges) can be filtered out.
fn resolve_drag_drop(
    src_parked: bool,
    src_slot: usize,
    parked_header: Option<Rect>,
    pointer: Option<egui::Pos2>,
    active_rects: &[Rect],
    parked_rects: &[Rect],
) -> Option<SidebarDrop> {
    let pos = pointer?;
    let into_parked = parked_header.is_some_and(|h| pos.y >= h.top());
    let rects = if into_parked {
        parked_rects
    } else {
        active_rects
    };
    let slot = drop_slot_from_rects(rects, pos.y);
    // Same-section drop onto the source's own edges leaves it in place.
    if into_parked == src_parked && (slot == src_slot || slot == src_slot + 1) {
        return None;
    }
    Some(SidebarDrop {
        parked: into_parked,
        slot,
    })
}

/// Y coordinate of the reorder indicator line for a drop at `slot` within
/// `rects` (the section's row rectangles, in display order).
fn reorder_line_y(rects: &[Rect], slot: usize) -> f32 {
    if slot == 0 {
        rects.first().map_or(0.0, |r| r.min.y)
    } else if slot >= rects.len() {
        rects.last().map_or(0.0, |r| r.max.y)
    } else {
        rects[slot - 1].max.y
    }
}

impl PlexiApp {
    /// A dot for each pane the context shows, grouped by window. The focused
    /// one is where going to the context lands.
    fn sidebar_dots(&self, ctx_id: u64) -> Vec<DotGroup> {
        let active = &self.windows[self.active_window];
        let mut windows: Vec<&crate::host::context::Window> = self
            .windows
            .iter()
            .filter(|window| window.context_id == ctx_id)
            .collect();
        let lands_on = if active.context_id == ctx_id {
            Some(active.window_id)
        } else {
            self.context_active_window
                .get(&ctx_id)
                .copied()
                .or_else(|| windows.first().map(|window| window.window_id))
        };
        windows.sort_by_key(|window| (window.grid_y, window.grid_x));
        windows
            .into_iter()
            .filter_map(|window| {
                let root = window.tree.root()?;
                let focused = window
                    .focused_pane
                    .filter(|_| lands_on == Some(window.window_id))
                    .and_then(|tile| match window.tree.tiles.get(tile) {
                        Some(Tile::Pane(pane)) => Some(*pane),
                        _ => None,
                    });
                let panes: Vec<PaneDot> =
                    crate::spatial::tiling::visible_panes(&window.tree.tiles, root)
                        .into_iter()
                        .filter_map(|id| {
                            let pane = window.panes.get(&id)?;
                            Some(PaneDot {
                                id,
                                name: pane.display_name().unwrap_or("Terminal").to_string(),
                                focused: focused == Some(id),
                                failed: pane.failed(),
                            })
                        })
                        .collect();
                (!panes.is_empty()).then_some(DotGroup {
                    panes,
                    is_active: window.window_id == active.window_id,
                })
            })
            .collect()
    }
}

const SIDEBAR_PANEL_ID: &str = "sidebar";
const SIDEBAR_DESIRED_WIDTH_ID: &str = "sidebar_desired_width";
const SIDEBAR_WAS_CLAMPED_ID: &str = "sidebar_was_clamped";
static LAST_LOGGED_SIDEBAR_MAX_BITS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

const _: () = assert!(
    crate::ui::style::SIDEBAR_MIN_W + crate::ui::style::SIDEBAR_CONTENT_MIN_W <= 400.0,
    "sidebar minimum width plus content-area floor must fit inside the 400pt minimum window width"
);

/// Compute the responsive `(default_width, min_width..=max_width)` for the
/// sidebar at `window_width`.
///
/// Expressed as a floor on the central content area
/// (`style::SIDEBAR_CONTENT_MIN_W`, 260 pt) rather than an arbitrary sidebar
/// fraction: `window_width - SIDEBAR_CONTENT_MIN_W` caps the sidebar's upper
/// bound (clamped to `SIDEBAR_MIN_W..=SIDEBAR_MAX_W`), and the default width
/// clamps into that range so even a 400-point window preserves 260 points for
/// panes.
pub(crate) fn sidebar_width_bounds(window_width: f32) -> (f32, std::ops::RangeInclusive<f32>) {
    let min_w = crate::ui::style::SIDEBAR_MIN_W;
    let max_for_content =
        (window_width - crate::ui::style::SIDEBAR_CONTENT_MIN_W).max(min_w);
    let max_w = max_for_content.min(crate::ui::style::SIDEBAR_MAX_W);
    let default_w = crate::ui::style::SIDEBAR_DEFAULT_W.clamp(min_w, max_w);
    (default_w, min_w..=max_w)
}

impl PlexiApp {
    /// Render the left sidebar panel with a responsive width clamp that
    /// preserves at least [`crate::ui::style::SIDEBAR_CONTENT_MIN_W`] for the
    /// central content area, restoring the unclamped width when the window
    /// widens again.
    pub(crate) fn show_sidebar_panel(&mut self, ui: &mut egui::Ui) {
        let window_width = ui.available_width();
        let (default_w, size_range) = sidebar_width_bounds(window_width);
        let min_w = *size_range.start();
        let max_w = *size_range.end();
        let max_bits = max_w.to_bits();
        if LAST_LOGGED_SIDEBAR_MAX_BITS.swap(max_bits, std::sync::atomic::Ordering::Relaxed)
            != max_bits
        {
            log::info!(
                "sidebar: width_bounds default={default_w:.1} range={min_w:.1}..={max_w:.1} window_width={window_width:.1} content_min={:.1}",
                crate::ui::style::SIDEBAR_CONTENT_MIN_W,
            );
        }

        let panel_id = egui::Id::new(SIDEBAR_PANEL_ID);
        let desired_id = egui::Id::new(SIDEBAR_DESIRED_WIDTH_ID);
        let clamped_id = egui::Id::new(SIDEBAR_WAS_CLAMPED_ID);
        let ctx = ui.ctx().clone();
        let desired_w = ctx
            .data(|d| d.get_temp::<f32>(desired_id))
            .unwrap_or(crate::ui::style::SIDEBAR_DEFAULT_W)
            .clamp(
                crate::ui::style::SIDEBAR_MIN_W,
                crate::ui::style::SIDEBAR_MAX_W,
            );
        let was_clamped = ctx
            .data(|d| d.get_temp::<bool>(clamped_id))
            .unwrap_or(false);

        if let Some(mut state) = egui::containers::panel::PanelState::load(&ctx, panel_id) {
            let current_w = state.rect.width();
            let target_w = if was_clamped {
                desired_w.clamp(min_w, max_w)
            } else {
                current_w.clamp(min_w, max_w)
            };
            if (current_w - target_w).abs() > f32::EPSILON {
                state.rect.max.x = state.rect.min.x + target_w;
                ctx.data_mut(|d| d.insert_persisted(panel_id, state));
            }
        }

        egui::Panel::left(SIDEBAR_PANEL_ID)
            .default_size(default_w)
            .size_range(size_range)
            .resizable(true)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(self.colors.bg_sidebar)
                    .inner_margin(egui::Margin::same(0)),
            )
            .show_inside(ui, |ui| {
                ui.set_max_width(ui.available_width().min(max_w));
                crate::platform::ui_profile::time("sidebar", || self.draw_sidebar(ui));
            });

        if let Some(state) = egui::containers::panel::PanelState::load(&ctx, panel_id) {
            let actual_w = state.rect.width();
            let is_clamped =
                max_w < desired_w - f32::EPSILON && actual_w >= max_w - f32::EPSILON;
            ctx.data_mut(|d| {
                d.insert_temp(clamped_id, is_clamped);
                if !is_clamped {
                    d.insert_temp(desired_id, actual_w);
                }
            });
        }
    }

    pub(crate) fn draw_sidebar(&mut self, ui: &mut egui::Ui) {
        let (_, clamp_range) = sidebar_width_bounds(ui.ctx().content_rect().width());
        let sidebar_width = ui.available_width().min(*clamp_range.end());
        ui.set_max_width(sidebar_width);
        // Header
        ui.add_space(8.0);
        let mut add_clicked = false;
        ui.horizontal(|ui| {
            ui.add_space(16.0);
            ui.label(
                RichText::new("Contexts")
                    .size(10.0)
                    .color(self.colors.text_section),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(12.0);
                let add = button::toolbar_button(
                    ui,
                    button::KitButton::new("+", &self.colors)
                        .text_color(self.colors.text_dim)
                        .surface(self.colors.bg_sidebar),
                    "New context",
                );
                if add.clicked() {
                    add_clicked = true;
                }
            });
        });
        ui.add_space(4.0);

        let num_contexts = self.router.len();
        let mut clicked_context: Option<usize> = None;
        let mut go_to_pane: Option<u64> = None;
        let mut delete_context: Option<usize> = None;
        let mut menu_action: Option<(usize, WindowMenuAction)> = None;
        let mut active_rects: Vec<Rect> = Vec::with_capacity(num_contexts);
        let mut parked_rects: Vec<Rect> = Vec::with_capacity(num_contexts);
        let mut drag_released = false;
        let mut unpark_context: Option<usize> = None;
        let mut parked_header_rect: Option<Rect> = None;
        let active_idx = self.router.active_idx();
        let (parked_order, active_order): (Vec<usize>, Vec<usize>) =
            (0..num_contexts).partition(|&i| self.router.get(i).parked);

        egui::ScrollArea::vertical()
            .id_salt("sidebar_contexts")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // ── Active contexts ─────────────────────────────────────────────
                let active_count = active_order.len();
                for (display_idx, &i) in active_order.iter().enumerate() {
                    let context = self.router.get(i);
                    let ctx_id = context.context_id;
                    let (action, response) = SidebarRow {
                        name: &context.name.to_string(),
                        root: &context.root,
                        index: Some(display_idx),
                        groups: &self.sidebar_dots(ctx_id),
                        is_active: i == active_idx,
                        is_dragging: self.drag_context == Some(i),
                        any_dragging: self.drag_context.is_some(),
                        can_delete: num_contexts > 1 && self.drag_context.is_none(),
                    }
                    .show(ui, egui::Id::new(("ctx", i)), &self.colors);

                    active_rects.push(response.rect);

                    match action {
                        SidebarAction::DragStart => {
                            self.drag_context = Some(i);
                        }
                        SidebarAction::DragEnd => {
                            drag_released = true;
                        }
                        _ => {}
                    }

                    if delete_context.is_none() {
                        response.context_menu(|ui| {
                            if crate::ui::button::menu_item(ui, "Rename", &self.colors).clicked() {
                                menu_action = Some((i, WindowMenuAction::Rename));
                                ui.close();
                            }
                            if crate::ui::button::menu_item(ui, "Edit Description", &self.colors)
                                .clicked()
                            {
                                menu_action = Some((i, WindowMenuAction::EditDescription));
                                ui.close();
                            }
                            ui.separator();
                            if display_idx > 0 {
                                if crate::ui::button::menu_item(ui, "Move to Top", &self.colors)
                                    .clicked()
                                {
                                    menu_action = Some((i, WindowMenuAction::MoveToTop));
                                    ui.close();
                                }
                                if crate::ui::button::menu_item(ui, "Move Up", &self.colors)
                                    .clicked()
                                {
                                    menu_action = Some((i, WindowMenuAction::MoveUp));
                                    ui.close();
                                }
                            }
                            if display_idx + 1 < active_count {
                                if crate::ui::button::menu_item(ui, "Move Down", &self.colors)
                                    .clicked()
                                {
                                    menu_action = Some((i, WindowMenuAction::MoveDown));
                                    ui.close();
                                }
                                if crate::ui::button::menu_item(ui, "Move to Bottom", &self.colors)
                                    .clicked()
                                {
                                    menu_action = Some((i, WindowMenuAction::MoveToBottom));
                                    ui.close();
                                }
                            }
                            ui.separator();
                            if let Some(source) =
                                self.windows[self.active_window].focused_root_source()
                            {
                                if crate::ui::button::menu_item(
                                    ui,
                                    "Set root to current path",
                                    &self.colors,
                                )
                                .clicked()
                                {
                                    menu_action = Some((i, WindowMenuAction::SetRoot(source)));
                                    ui.close();
                                }
                            }
                            if crate::ui::button::menu_item(ui, "Edit root\u{2026}", &self.colors)
                                .clicked()
                            {
                                menu_action = Some((i, WindowMenuAction::OpenRootOverlay(ctx_id)));
                                ui.close();
                            }
                            if num_contexts > 1 {
                                ui.separator();
                                if crate::ui::button::menu_item(ui, "Park", &self.colors).clicked()
                                {
                                    menu_action = Some((i, WindowMenuAction::Park));
                                    ui.close();
                                }
                                if crate::ui::button::menu_item(ui, "Delete", &self.colors)
                                    .clicked()
                                {
                                    menu_action = Some((i, WindowMenuAction::Delete));
                                    ui.close();
                                }
                            }
                        });

                        match action {
                            SidebarAction::Delete => {
                                delete_context = Some(i);
                            }
                            SidebarAction::Rename => {
                                menu_action = Some((i, WindowMenuAction::Rename));
                            }
                            SidebarAction::GoToPane(pane) => {
                                go_to_pane = Some(pane);
                            }
                            SidebarAction::Activate => {
                                clicked_context = Some(i);
                            }
                            _ => {}
                        }
                    }
                }

                // ── Parked section ──────────────────────────────────────────────
                // The header doubles as a drop target: while a context is being
                // dragged, render it even when empty so the drag can release onto it.
                let parked_count = parked_order.len();
                if parked_count > 0 || self.drag_context.is_some() {
                    ui.add_space(8.0);

                    let divider_id = egui::Id::new("parked_divider");
                    let expanded = self.parked_section_expanded
                        || self.router.get(active_idx).parked;
                    let label = if parked_count > 0 {
                        format!("Parked ({parked_count})")
                    } else {
                        "Parked".to_string()
                    };

                    let response = ListDropdownHeader::new(&label, expanded).indent(12.0).show(
                        ui,
                        divider_id,
                        &self.colors,
                    );
                    parked_header_rect = Some(response.rect);
                    if response.clicked() {
                        self.parked_section_expanded = !self.parked_section_expanded;
                    }
                    ui.add_space(4.0);

                    if expanded {
                        for &i in &parked_order {
                            let context = self.router.get(i);
                            let (action, response) = SidebarRow {
                                name: &context.name.to_string(),
                                root: &context.root,
                                index: None,
                                groups: &self.sidebar_dots(context.context_id),
                                is_active: i == active_idx,
                                is_dragging: self.drag_context == Some(i),
                                any_dragging: self.drag_context.is_some(),
                                can_delete: false,
                            }
                            .show(ui, egui::Id::new(("parked_ctx", i)), &self.colors);

                            parked_rects.push(response.rect);

                            response.context_menu(|ui| {
                                if crate::ui::button::menu_item(ui, "Unpark", &self.colors)
                                    .clicked()
                                {
                                    unpark_context = Some(i);
                                    ui.close();
                                }
                            });

                            match action {
                                SidebarAction::DragStart => {
                                    self.drag_context = Some(i);
                                }
                                SidebarAction::DragEnd => {
                                    drag_released = true;
                                }
                                SidebarAction::GoToPane(pane) => {
                                    unpark_context = Some(i);
                                    go_to_pane = Some(pane);
                                }
                                SidebarAction::Activate => {
                                    unpark_context = Some(i);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            });

        // Resolve the drag target once and use it for both the drop affordance
        // and the release action. The Parked header is the section boundary:
        // dropping at/below it targets the parked list, above it the active
        // list — in either case at a chosen slot, so a drag can park, unpark,
        // and reorder within either list.
        let pointer_pos = ui.input(|i| i.pointer.hover_pos());
        let src_section = self.drag_context.map(|src| {
            let src_parked = self.router.get(src).parked;
            let src_slot = if src_parked {
                parked_order.iter().position(|&i| i == src).unwrap_or(0)
            } else {
                active_order.iter().position(|&i| i == src).unwrap_or(0)
            };
            (src_parked, src_slot)
        });
        let drop_target = src_section.and_then(|(src_parked, src_slot)| {
            resolve_drag_drop(
                src_parked,
                src_slot,
                parked_header_rect,
                pointer_pos,
                &active_rects,
                &parked_rects,
            )
        });

        // Drop affordance: a reorder line within the target section, or — when
        // dropping into an empty Parked list — an outline of the header itself.
        if let Some(drop) = drop_target {
            let target_rects = if drop.parked {
                &parked_rects
            } else {
                &active_rects
            };
            if drop.parked && parked_rects.is_empty() {
                // Border only — a fill would paint over the header label drawn
                // earlier this frame and hide the "Parked" text.
                if let Some(rect) = parked_header_rect {
                    ui.painter().rect_stroke(
                        rect.shrink(2.0),
                        crate::ui::style::RADIUS_SM,
                        Stroke::new(1.5_f32, self.colors.accent),
                        egui::StrokeKind::Inside,
                    );
                }
            } else {
                let line_y = reorder_line_y(target_rects, drop.slot);
                let x0 = target_rects.first().map_or(0.0, |r| r.min.x);
                ui.painter().line_segment(
                    [
                        egui::pos2(x0, line_y),
                        egui::pos2(x0 + sidebar_width, line_y),
                    ],
                    Stroke::new(2.0_f32, self.colors.accent),
                );
            }
        }

        if drag_released {
            if let (Some(src), Some(drop), Some((src_parked, src_slot))) =
                (self.drag_context, drop_target, src_section)
            {
                // Rebuild the active/parked section lists with `src` moved to its
                // new home, then commit the full ordering + parked flag at once.
                let mut new_active = active_order.clone();
                let mut new_parked = parked_order.clone();
                if src_parked {
                    new_parked.retain(|&i| i != src);
                } else {
                    new_active.retain(|&i| i != src);
                }
                let dest = if drop.parked {
                    &mut new_parked
                } else {
                    &mut new_active
                };
                // Same-section moves past the source's old slot shift down by one
                // once it is removed.
                let slot = if drop.parked == src_parked && drop.slot > src_slot {
                    drop.slot - 1
                } else {
                    drop.slot
                };
                dest.insert(slot.min(dest.len()), src);

                let src_id = self.router.get(src).context_id;
                let was_active = self.router.active_idx() == src;
                self.router.get_mut(src).parked = drop.parked;
                let mut new_order = new_active;
                new_order.extend(new_parked);
                self.router.apply_order(&new_order);
                self.cancel_context_rename("sidebar reorder");

                let new_src_idx = self
                    .router
                    .position(|c| c.context_id == src_id)
                    .unwrap_or(self.router.active_idx());
                if drop.parked && !src_parked {
                    log::info!("sidebar: drag-park context id={src_id} slot={}", drop.slot);
                    if was_active {
                        // Hand focus to the nearest unparked neighbor.
                        let len = self.router.len();
                        let next = (1..len)
                            .map(|o| (new_src_idx + o) % len)
                            .find(|&i| !self.router.get(i).parked);
                        if let Some(n) = next {
                            self.switch_workspace(n);
                        }
                    }
                } else if !drop.parked && src_parked {
                    log::info!(
                        "sidebar: drag-unpark context id={src_id} slot={}",
                        drop.slot
                    );
                    self.switch_workspace(new_src_idx);
                } else {
                    log::info!(
                        "sidebar: drag-reorder context id={src_id} parked={} slot={}",
                        drop.parked,
                        drop.slot
                    );
                }
                self.mark_workspace_dirty();
            }
            self.drag_context = None;
        }

        if let Some(pane) = go_to_pane {
            if let Some(i) = unpark_context.take() {
                self.unpark_context(i);
            }
            let found = self.pane_navigate(pane);
            log::info!("sidebar: pip jump pane={pane} found={found}");
        } else if let Some(i) = unpark_context {
            self.unpark_context(i);
        } else if let Some((i, action)) = menu_action {
            match action {
                WindowMenuAction::Rename => {
                    self.open_context_rename(i);
                }
                WindowMenuAction::EditDescription => {
                    self.open_description_edit(i);
                }
                WindowMenuAction::MoveToTop => {
                    self.cancel_context_rename("sidebar reorder");
                    self.router.reorder(i, ContextMove::Top);
                }
                WindowMenuAction::MoveUp => {
                    self.cancel_context_rename("sidebar reorder");
                    self.router.reorder(i, ContextMove::Up);
                }
                WindowMenuAction::MoveDown => {
                    self.cancel_context_rename("sidebar reorder");
                    self.router.reorder(i, ContextMove::Down);
                }
                WindowMenuAction::MoveToBottom => {
                    self.cancel_context_rename("sidebar reorder");
                    self.router.reorder(i, ContextMove::Bottom);
                }
                WindowMenuAction::SetRoot(source) => {
                    let context_id = self.router.get(i).context_id;
                    if let Err(error) = self.commit_context_root(context_id, &source) {
                        self.notice(&format!("Could not set the context's folder: {error}"));
                    }
                }
                WindowMenuAction::OpenRootOverlay(id) => {
                    let Some(root) = self.context_root_for(id) else {
                        return;
                    };
                    let existing = root.display().to_string();
                    log::info!("TextInputOverlay: opened target=ContextRoot({id}) via sidebar");
                    self.text_overlay_browse_rx = None;
                    self.text_overlay = Some((
                        crate::app::TextInputOverlay {
                            label: "Set context root".to_string(),
                            hint: "/path/to/project or ~/...".to_string(),
                            buffer: existing,
                            session: crate::ui::text_field::OpenSession::new(),
                        },
                        crate::app::OverlayTarget::ContextRoot(id),
                    ));
                }
                WindowMenuAction::Park => {
                    self.park_context(i);
                }
                WindowMenuAction::Delete => {
                    self.delete_context(i);
                }
            }
        } else if let Some(i) = delete_context {
            self.delete_context(i);
        } else if let Some(i) = clicked_context {
            self.switch_workspace(i);
        }

        if add_clicked {
            self.new_context();
            self.mark_workspace_dirty();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2, Rect};

    // Two stacked active rows (y in [0,20] and [20,40]), the Parked header at
    // y in [50,70], and two parked rows below it (y in [70,90] and [90,110]).
    fn active_rects() -> Vec<Rect> {
        vec![
            Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 20.0)),
            Rect::from_min_size(pos2(0.0, 20.0), vec2(100.0, 20.0)),
        ]
    }
    fn parked_rects() -> Vec<Rect> {
        vec![
            Rect::from_min_size(pos2(0.0, 70.0), vec2(100.0, 20.0)),
            Rect::from_min_size(pos2(0.0, 90.0), vec2(100.0, 20.0)),
        ]
    }
    fn header() -> Rect {
        Rect::from_min_size(pos2(0.0, 50.0), vec2(100.0, 20.0))
    }

    fn resolve(
        src_parked: bool,
        src_slot: usize,
        pointer_y: f32,
        parked_rects: &[Rect],
    ) -> Option<SidebarDrop> {
        resolve_drag_drop(
            src_parked,
            src_slot,
            Some(header()),
            Some(pos2(10.0, pointer_y)),
            &active_rects(),
            parked_rects,
        )
    }

    #[test]
    fn active_dragged_into_empty_parked_parks() {
        // No parked rows yet; dropping below the header targets parked slot 0.
        let target = resolve(false, 0, 60.0, &[]);
        assert_eq!(
            target,
            Some(SidebarDrop {
                parked: true,
                slot: 0
            })
        );
    }

    #[test]
    fn active_dragged_between_parked_rows_picks_slot() {
        // Pointer over the gap between the two parked rows → parked slot 1.
        let target = resolve(false, 0, 88.0, &parked_rects());
        assert_eq!(
            target,
            Some(SidebarDrop {
                parked: true,
                slot: 1
            })
        );
    }

    #[test]
    fn parked_dragged_into_active_unparks_at_slot() {
        // Dragging parked row, pointer over the first active row → active slot 0.
        let target = resolve(true, 0, 5.0, &parked_rects());
        assert_eq!(
            target,
            Some(SidebarDrop {
                parked: false,
                slot: 0
            })
        );
    }

    #[test]
    fn reorder_within_active_list() {
        // Dragging active row 0 down past the last active row → active slot 2.
        let target = resolve(false, 0, 35.0, &parked_rects());
        assert_eq!(
            target,
            Some(SidebarDrop {
                parked: false,
                slot: 2
            })
        );
    }

    #[test]
    fn reorder_within_parked_list() {
        // Dragging parked row 0 (src_slot 0) past parked row 1 → parked slot 2.
        let target = resolve(true, 0, 105.0, &parked_rects());
        assert_eq!(
            target,
            Some(SidebarDrop {
                parked: true,
                slot: 2
            })
        );
    }

    #[test]
    fn dropping_on_own_active_slot_is_a_noop() {
        // Active row 0, pointer still over row 0 (slot 0 or 1) → no move.
        assert_eq!(resolve(false, 0, 5.0, &parked_rects()), None);
        assert_eq!(resolve(false, 0, 25.0, &parked_rects()), None);
    }

    #[test]
    fn dropping_on_own_parked_slot_is_a_noop() {
        // Parked row 0 (src_slot 0), pointer over its own row edges → no move.
        assert_eq!(resolve(true, 0, 75.0, &parked_rects()), None);
        assert_eq!(resolve(true, 0, 95.0, &parked_rects()), None);
    }

    #[test]
    fn no_pointer_is_a_noop() {
        let target = resolve_drag_drop(
            false,
            0,
            Some(header()),
            None,
            &active_rects(),
            &parked_rects(),
        );
        assert_eq!(target, None);
    }

    #[test]
    fn reorder_line_y_clamps_to_section_bounds() {
        let rects = active_rects();
        assert_eq!(reorder_line_y(&rects, 0), 0.0); // top edge
        assert_eq!(reorder_line_y(&rects, 1), 20.0); // between rows
        assert_eq!(reorder_line_y(&rects, 2), 40.0); // bottom edge
        assert_eq!(reorder_line_y(&rects, 99), 40.0); // past end clamps
    }

    #[test]
    fn sidebar_width_bounds_preserves_content_floor_at_400pt_and_standard_widths() {
        use crate::ui::style::{
            SIDEBAR_CONTENT_MIN_W, SIDEBAR_DEFAULT_W, SIDEBAR_MAX_W, SIDEBAR_MIN_W,
        };

        // At the host's 400-point minimum window width, the sidebar clamps to
        // SIDEBAR_MIN_W (140 pt) so at least SIDEBAR_CONTENT_MIN_W (260 pt)
        // remains for the central content area.
        let (default_400, range_400) = sidebar_width_bounds(400.0);
        assert_eq!(default_400, SIDEBAR_MIN_W);
        assert_eq!(*range_400.start(), SIDEBAR_MIN_W);
        assert_eq!(*range_400.end(), 400.0 - SIDEBAR_CONTENT_MIN_W);
        assert!(400.0 - *range_400.end() >= SIDEBAR_CONTENT_MIN_W);

        // At an intermediate narrow width (460 pt), the sidebar cap is 200 pt
        // and the default clamps to 200 pt, keeping the 260 pt content floor.
        let (default_460, range_460) = sidebar_width_bounds(460.0);
        assert_eq!(default_460, 200.0);
        assert_eq!(*range_460.end(), 200.0);
        assert!(460.0 - *range_460.end() >= SIDEBAR_CONTENT_MIN_W);

        // At 520 pt (responsive narrow breakpoint), the default 220 pt fits
        // while the user resize cap is 260 pt (520 - 260).
        let (default_520, range_520) = sidebar_width_bounds(520.0);
        assert_eq!(default_520, SIDEBAR_DEFAULT_W);
        assert_eq!(*range_520.end(), 520.0 - SIDEBAR_CONTENT_MIN_W);

        // At standard widths (800 pt, 1280 pt), the full SIDEBAR_MIN_W..=SIDEBAR_MAX_W
        // range and SIDEBAR_DEFAULT_W are available.
        for &w in &[800.0_f32, 1280.0, 1400.0] {
            let (default_w, range) = sidebar_width_bounds(w);
            assert_eq!(default_w, SIDEBAR_DEFAULT_W);
            assert_eq!(*range.start(), SIDEBAR_MIN_W);
            assert_eq!(*range.end(), SIDEBAR_MAX_W);
            assert!(w - *range.end() >= SIDEBAR_CONTENT_MIN_W);
        }
    }
}
