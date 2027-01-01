//! How a window's panes are laid out and drawn: the tab bar over a group of
//! tabs, one pane in its frame, and what the tile tree asks the host.

use crate::host::pane::Pane;
use crate::render::terminal_pane::{self, TerminalInput};
use crate::ui::style;
use crate::ui::theme::Colors;
use egui_term::TerminalTheme;
use egui_tiles::{
    Behavior, ResizeState, SimplificationOptions, TabState, TileId, Tiles, UiResponse,
};
use plexi_host_model::model::PaneId;
use std::collections::{HashMap, HashSet};

pub(crate) const TAB_BAR_HEIGHT: f32 = style::PANE_HEADER_HEIGHT;

/// The dot on the tab of a pane whose process failed.
const PIP_RADIUS: f32 = 4.0;
const PIP_LEFT_PAD: f32 = 7.0;

/// The one set of options every window tree is simplified with: egui's own
/// pass at the start of `Tree::ui` (through `PlexiBehavior`) and
/// `Window::simplify_and_reconcile`. Every pane sits in a Tabs container.
pub(crate) fn host_simplification_options() -> SimplificationOptions {
    SimplificationOptions {
        all_panes_must_have_tabs: true,
        ..SimplificationOptions::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabBarAction {
    Switch(usize),
    Reorder { from_idx: usize, to_idx: usize },
}

#[derive(Clone, Copy)]
struct TabDragState {
    container_tile: TileId,
    from_idx: usize,
    start_pos: egui::Pos2,
}

#[derive(Clone)]
pub struct TabGroupInfo {
    pub active_idx: usize,
    /// Primary pane ID for each tab, in display order.
    pub members: Vec<PaneId>,
    /// The TileId of the `Container::Tabs` that owns this group.
    pub container_tile: TileId,
}

fn tab_drop_marker_x(bar_rect: egui::Rect, tab_width: f32, from_idx: usize, to_idx: usize) -> f32 {
    let target_left = bar_rect.left() + to_idx as f32 * tab_width;
    if to_idx > from_idx {
        target_left + tab_width
    } else {
        target_left
    }
}

pub(crate) struct TabBarPaintParams<'a> {
    pub bar_rect: egui::Rect,
    pub group: &'a TabGroupInfo,
    pub tab_labels: &'a HashMap<PaneId, String>,
    /// Panes whose process ended with an error.
    pub failed: &'a HashSet<PaneId>,
    pub colors: &'a Colors,
    pub font_size: f32,
}

/// Render a full-width tab bar and return a switch/reorder action, if any.
/// The caller must pre-allocate `bar_rect` (typically `TAB_BAR_HEIGHT` px tall)
/// and advance the cursor past it.
pub(crate) fn paint_tab_bar(
    ctx: &egui::Context,
    painter: &egui::Painter,
    params: TabBarPaintParams<'_>,
) -> Option<TabBarAction> {
    let TabBarPaintParams {
        bar_rect,
        group,
        tab_labels,
        failed,
        colors,
        font_size,
    } = params;
    painter.rect_filled(bar_rect, 0.0, colors.pane_header_bg());

    let tab_count = group.members.len();
    if tab_count == 0 {
        return None;
    }

    let tab_width = bar_rect.width() / tab_count as f32;
    let accent_bar_height = 2.0;
    let font = egui::FontId::proportional(font_size);

    let tab_idx_at = |pos: egui::Pos2| -> Option<usize> {
        if !bar_rect.contains(pos) {
            return None;
        }
        Some((((pos.x - bar_rect.left()) / tab_width).floor() as usize).min(tab_count - 1))
    };

    let drag_id = egui::Id::new(("plexi_tab_drag", group.container_tile));
    // A press a surface above owns never starts a tab gesture.
    let admitted = crate::app::input_owner::pointer_admitted(ctx);
    let (pressed, down, released, pos) = ctx.input(|i| {
        (
            i.pointer.primary_pressed() && admitted,
            i.pointer.primary_down(),
            i.pointer.any_released(),
            i.pointer.interact_pos(),
        )
    });
    let mut action = None;
    let mut drag_marker: Option<(usize, egui::Pos2)> = None;

    if pressed {
        if let Some(pos) = pos {
            if let Some(from_idx) = tab_idx_at(pos) {
                ctx.data_mut(|d| {
                    d.insert_temp(
                        drag_id,
                        TabDragState {
                            container_tile: group.container_tile,
                            from_idx,
                            start_pos: pos,
                        },
                    );
                });
            }
        }
    }

    if released {
        let state = ctx.data(|d| d.get_temp::<TabDragState>(drag_id));
        ctx.data_mut(|d| d.remove::<TabDragState>(drag_id));
        if let (Some(state), Some(pos)) = (state, pos) {
            if state.container_tile == group.container_tile {
                let moved = pos.distance_sq(state.start_pos) > 16.0;
                if moved {
                    if let Some(to_idx) = tab_idx_at(pos) {
                        if to_idx != state.from_idx {
                            action = Some(TabBarAction::Reorder {
                                from_idx: state.from_idx,
                                to_idx,
                            });
                        }
                    }
                } else if let Some(idx) = tab_idx_at(pos) {
                    if idx != group.active_idx {
                        action = Some(TabBarAction::Switch(idx));
                    }
                }
            }
        }
    } else if !down {
        ctx.data_mut(|d| d.remove::<TabDragState>(drag_id));
    } else if let Some(pos) = pos {
        let state = ctx.data(|d| d.get_temp::<TabDragState>(drag_id));
        if let Some(state) = state {
            if state.container_tile == group.container_tile
                && pos.distance_sq(state.start_pos) > 16.0
            {
                if let Some(to_idx) = tab_idx_at(pos) {
                    if to_idx != state.from_idx {
                        drag_marker = Some((state.from_idx, pos));
                    }
                }
            }
        }
    }

    for (i, &pane_id) in group.members.iter().enumerate() {
        let is_active = i == group.active_idx;
        let tab_rect = egui::Rect::from_min_size(
            egui::pos2(bar_rect.left() + i as f32 * tab_width, bar_rect.top()),
            egui::vec2(tab_width, TAB_BAR_HEIGHT),
        );

        if is_active {
            painter.rect_filled(tab_rect, 0.0, colors.bg_active);
        }

        // Vertical divider between tabs (skip before first)
        if i > 0 {
            let divider_x = tab_rect.left();
            let inset = 4.0;
            painter.line_segment(
                [
                    egui::pos2(divider_x, bar_rect.top() + inset),
                    egui::pos2(divider_x, bar_rect.bottom() - inset),
                ],
                egui::Stroke::new(1.5_f32, colors.border),
            );
        }

        let mut content_left = tab_rect.left();
        if failed.contains(&pane_id) {
            painter.circle_filled(
                egui::pos2(tab_rect.left() + PIP_LEFT_PAD + PIP_RADIUS, tab_rect.center().y),
                PIP_RADIUS,
                colors.danger,
            );
            content_left += PIP_LEFT_PAD + PIP_RADIUS * 2.0;
        }

        let label = tab_labels
            .get(&pane_id)
            .cloned()
            .unwrap_or_else(|| "Tab".to_string());

        let text_color = if is_active {
            colors.text_primary
        } else {
            colors.text_secondary(colors.pane_header_bg())
        };
        let text_pad = 8.0;
        let max_text_width = (tab_rect.right() - content_left - text_pad).max(0.0);

        let mut layout_job = egui::text::LayoutJob::default();
        layout_job.append(
            &label,
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: text_color,
                ..Default::default()
            },
        );
        layout_job.wrap = egui::text::TextWrapping {
            max_width: max_text_width,
            max_rows: 1,
            break_anywhere: true,
            overflow_character: Some('…'),
        };
        let galley = painter.ctx().fonts_mut(|f| f.layout_job(layout_job));

        let text_pos = egui::pos2(
            content_left + (tab_rect.right() - content_left) / 2.0 - galley.size().x / 2.0,
            tab_rect.center().y - galley.size().y / 2.0,
        );
        crate::ui::snap::galley_snapped(painter, text_pos, galley, text_color);

        if is_active {
            let accent_rect = egui::Rect::from_min_size(
                egui::pos2(tab_rect.left(), tab_rect.bottom() - accent_bar_height),
                egui::vec2(tab_width, accent_bar_height),
            );
            painter.rect_filled(accent_rect, 0.0, colors.accent);
        }
    }

    if let Some((from_idx, pos)) = drag_marker {
        if let Some(to_idx) = tab_idx_at(pos) {
            let x = tab_drop_marker_x(bar_rect, tab_width, from_idx, to_idx);
            let marker_rect = egui::Rect::from_center_size(
                egui::pos2(x, bar_rect.center().y),
                egui::vec2(3.0, TAB_BAR_HEIGHT - 3.0),
            );
            painter.rect_filled(
                marker_rect,
                crate::ui::style::radius_fit(marker_rect),
                colors.accent,
            );
        }
    }

    action
}

/// Draws the panes of one window for one frame, and collects what the user did
/// to them.
pub(crate) struct PlexiBehavior<'a> {
    pub panes: &'a mut crate::host::context::PaneMap,
    pub theme: TerminalTheme,
    pub colors: Colors,
    pub tab_info: HashMap<TileId, TabGroupInfo>,
    pub tab_labels: HashMap<PaneId, String>,
    /// Panes with a name of their own, which get a header even without tabs.
    pub pane_names: HashMap<PaneId, String>,
    pub zoomed_pane: Option<TileId>,
    /// The pane shown as focused. `None` while a dialog owns the keyboard.
    pub owner_pane: Option<PaneId>,
    /// This frame's keys, for the focused terminal. Taken once.
    pub focused_terminal_input: Option<TerminalInput>,
    pub frame_modifiers: egui::Modifiers,
    /// False while a press belongs to a surface above the panes.
    pub pointer_admitted: bool,
    /// Pointer position during an OS file drag, where egui's is stale.
    pub drag_cursor_pos: Option<egui::Pos2>,
    pub hovered_files: bool,
    /// Ctrl is down: show each pane's id over it.
    pub ctrl_held: bool,
    pub unfocused_opacity: Option<f32>,
    pub pane_gap: f32,
    pub pane_corner_radius: Option<u8>,
    pub pane_title_font_size: f32,
    /// The instant terminals observe this frame's layout at.
    pub resize_now: std::time::Instant,

    // What happened this frame.
    pub new_focused: Option<TileId>,
    pub close_exited: bool,
    pub tab_action: Option<(TileId, TabBarAction)>,
    pub resized: bool,
    pub tile_dropped: bool,
}

/// Where one pane is drawn this frame: its tile, or the whole canvas when it
/// is zoomed. Nothing else about it differs between the two.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PaneViewport {
    /// Takes clicks and file drags, and clips the content.
    pub(crate) rect: egui::Rect,
    /// The pane is the only drop target (zoom), so a drop needs no pointer
    /// position: macOS reports a stale pointer during OS-level file drags.
    pub(crate) sole_drop_target: bool,
}

impl PlexiBehavior<'_> {
    /// Draw one pane into `ui`, whose max rect is the pane's frame.
    pub(crate) fn present_pane(
        &mut self,
        ui: &mut egui::Ui,
        tile_id: TileId,
        pane_id: PaneId,
        viewport: PaneViewport,
    ) {
        let PaneViewport {
            rect: hit_rect,
            sole_drop_target,
        } = viewport;
        let visible = hit_rect.width() > 0.5 && hit_rect.height() > 0.5;
        let pointer = ui.input(|i| i.pointer.interact_pos());
        let pointer_inside = visible && pointer.is_some_and(|pos| hit_rect.contains(pos));
        // A press over a menu or dialog above the pane belongs to that.
        let on_this_layer = pointer.is_none_or(|pos| {
            ui.ctx()
                .layer_id_at(pos)
                .is_none_or(|layer| layer == ui.layer_id())
        });
        let clicked = self.pointer_admitted
            && ui.input(|i| i.pointer.any_pressed())
            && pointer_inside
            && on_this_layer;
        let file_drag = if sole_drop_target {
            ui.input(|i| !i.raw.hovered_files.is_empty() || !i.raw.dropped_files.is_empty())
        } else {
            match self.drag_cursor_pos {
                Some(pos) => visible && hit_rect.contains(pos),
                None => self.hovered_files && pointer_inside,
            }
        };
        if clicked || file_drag {
            self.new_focused = Some(tile_id);
        }

        let is_focused = self.owner_pane == Some(pane_id);
        if let Some(opacity) = self.unfocused_opacity.filter(|o| !is_focused && *o < 1.0) {
            ui.set_opacity(opacity);
        }

        let failed: HashSet<PaneId> = self
            .tab_info
            .get(&tile_id)
            .into_iter()
            .flat_map(|group| &group.members)
            .filter(|id| self.panes.get(id).is_some_and(Pane::failed))
            .copied()
            .collect();
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        if file_drag {
            write_dropped_paths_to_terminal(ui, pane);
        }

        let pane_rect = ui.available_rect_before_wrap();
        ui.painter()
            .rect_filled(pane_rect, 0.0, self.colors.terminal_bg);
        let mut content = ui.new_child(egui::UiBuilder::new().max_rect(pane_rect));
        content.set_clip_rect(hit_rect);
        let input = is_focused
            .then(|| self.focused_terminal_input.take())
            .flatten()
            .unwrap_or_else(|| TerminalInput {
                keyboard_events: Vec::new(),
                modifiers: self.frame_modifiers,
            });
        let (close_exited, tab_action) = crate::platform::ui_profile::time("terminal", || {
            terminal_pane::render(
                &mut content,
                pane,
                is_focused,
                &self.theme,
                terminal_pane::Header {
                    group: self.tab_info.get(&tile_id),
                    tab_labels: &self.tab_labels,
                    name: self.pane_names.get(&pane_id).map(String::as_str),
                    failed: &failed,
                    font_size: self.pane_title_font_size,
                    colors: &self.colors,
                },
                input,
                self.resize_now,
            )
        });
        self.close_exited |= close_exited;
        if tab_action.is_some() {
            self.tab_action = tab_action;
        }

        if self.ctrl_held {
            let c = self.colors.text_primary;
            crate::ui::snap::text_snapped(
                ui.painter(),
                pane_rect.center(),
                egui::Align2::CENTER_CENTER,
                pane_id.to_string(),
                egui::FontId::proportional(style::TEXT_PANE_ID_GHOST),
                egui::Color32::from_rgba_unmultiplied(
                    c.r(),
                    c.g(),
                    c.b(),
                    style::PANE_ID_GHOST_ALPHA,
                ),
            );
        }

        let outer = ui.max_rect();
        style::mask_pane_corners(
            ui.painter(),
            outer,
            style::pane_radius(self.pane_corner_radius, outer),
            self.colors.bg_darkest,
        );
    }
}

impl Behavior<PaneId> for PlexiBehavior<'_> {
    fn on_edit(&mut self, action: egui_tiles::EditAction) {
        match action {
            egui_tiles::EditAction::TileResized => self.resized = true,
            egui_tiles::EditAction::TileDropped => self.tile_dropped = true,
            egui_tiles::EditAction::TileDragged | egui_tiles::EditAction::TabSelected => {}
        }
    }

    fn pane_ui(&mut self, ui: &mut egui::Ui, tile_id: TileId, pane_id: &mut PaneId) -> UiResponse {
        // The zoomed pane is drawn over everything afterwards and owns all
        // input, so the tiles behind it are only filled.
        if self.zoomed_pane.is_some() {
            ui.painter().rect_filled(
                ui.available_rect_before_wrap(),
                0.0,
                self.colors.bg_darkest,
            );
            return UiResponse::None;
        }
        let viewport = PaneViewport {
            rect: ui.max_rect().intersect(ui.clip_rect()),
            sole_drop_target: false,
        };
        self.present_pane(ui, tile_id, *pane_id, viewport);
        UiResponse::None
    }

    fn tab_title_for_pane(&mut self, _pane: &PaneId) -> egui::WidgetText {
        // Each pane draws the tab bar itself; see `tab_ui`.
        Default::default()
    }

    fn simplification_options(&self) -> SimplificationOptions {
        host_simplification_options()
    }

    fn tab_ui(
        &mut self,
        _tiles: &mut Tiles<PaneId>,
        ui: &mut egui::Ui,
        id: egui::Id,
        _tile_id: TileId,
        _state: &TabState,
    ) -> egui::Response {
        let (_, rect) = ui.allocate_space(egui::Vec2::ZERO);
        ui.interact(rect, id, egui::Sense::hover())
    }

    fn tab_bar_height(&self, _style: &egui::Style) -> f32 {
        0.0
    }

    fn gap_width(&self, _style: &egui::Style) -> f32 {
        self.pane_gap
    }

    fn resize_stroke(&self, _style: &egui::Style, resize_state: ResizeState) -> egui::Stroke {
        match resize_state {
            ResizeState::Hovering | ResizeState::Dragging if self.zoomed_pane.is_none() => {
                egui::Stroke::new(2.0_f32, self.colors.text_primary)
            }
            _ => egui::Stroke::NONE,
        }
    }

    // The focus outline is painted after the tree, with the window's painter,
    // so it is not clipped to the tile.
    fn paint_on_top_of_tile(
        &self,
        _painter: &egui::Painter,
        _style: &egui::Style,
        _tile_id: TileId,
        _rect: egui::Rect,
    ) {
    }
}

/// Type the paths of files the user dropped, quoted for the pane's shell.
fn write_dropped_paths_to_terminal(ui: &egui::Ui, pane: &mut Pane) {
    for file in ui.input(|i| i.raw.dropped_files.clone()) {
        let Some(path) = &file.path else { continue };
        log::info!("drop: writing path to pane {}: {}", pane.id, path.display());
        pane.write(quote_dropped_path(&path.display().to_string()).into_bytes());
    }
}

/// Quote a path when the shell would read part of it as something else.
fn quote_dropped_path(path: &str) -> String {
    let special = if cfg!(windows) {
        "'()&;$`!#{}[],%^"
    } else {
        "\"'\\()&|;$`!#*?[]{}<>~"
    };
    if !path.contains(|c: char| c.is_whitespace() || special.contains(c)) {
        path.to_string()
    } else if cfg!(windows) {
        // PowerShell and cmd both accept double quotes, and a Windows path
        // cannot contain one.
        format!("\"{path}\"")
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

/// The panes a window shows, in reading order. Only the active tab of a group
/// counts.
pub(crate) fn visible_panes(tiles: &Tiles<PaneId>, root: TileId) -> Vec<PaneId> {
    use egui_tiles::{Container, Tile};
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(tile) = stack.pop() {
        match tiles.get(tile) {
            Some(Tile::Pane(pane)) => out.push(*pane),
            Some(Tile::Container(Container::Tabs(tabs))) => {
                stack.extend(tabs.active.or_else(|| tabs.children.first().copied()));
            }
            Some(Tile::Container(container)) => {
                let children: Vec<TileId> = container.children().copied().collect();
                stack.extend(children.into_iter().rev());
            }
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_drop_marker_tracks_insert_edge() {
        let bar = egui::Rect::from_min_size(egui::pos2(10.0, 0.0), egui::vec2(300.0, 20.0));
        assert_eq!(tab_drop_marker_x(bar, 100.0, 2, 0), 10.0);
        assert_eq!(tab_drop_marker_x(bar, 100.0, 0, 2), 310.0);
        assert_eq!(tab_drop_marker_x(bar, 100.0, 1, 1), 110.0);
    }

    #[cfg(unix)]
    #[test]
    fn a_dropped_path_reaches_the_shell_as_one_word() {
        assert_eq!(quote_dropped_path("/tmp/a.txt"), "/tmp/a.txt");
        assert_eq!(quote_dropped_path("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(quote_dropped_path("/tmp/it's"), "'/tmp/it'\\''s'");
        assert_eq!(quote_dropped_path("/tmp/*"), "'/tmp/*'");
    }
}
