//! One context in the sidebar: its number, name and folder, and a dot for each
//! pane, grouped by window.
//!
//! [`RowGeometry::measure`] works out every position once. Painting and hit
//! testing both read it, and nothing is wider than the panel offered: egui
//! would take an overflowing row as the panel's new width.

use crate::ui::foreground::{Role, Surface};
use crate::ui::list::{paint_selection, paint_text_centered, selection_inset};
use crate::ui::style;
use crate::ui::theme::Colors;
use egui::emath::GuiRounding;
use egui::{Color32, CornerRadius, CursorIcon, Id, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};

const ROW_INDENT: f32 = 4.0;
const GUTTER_W: f32 = 18.0;
const ROW_PAD_V: f32 = style::SPACE_MD;
const ROW_PAD_RIGHT: f32 = style::SPACE_MD;
const TIER_GAP: f32 = style::SPACE_SM;
const CLOSE_SLOT_W: f32 = 26.0;

/// Each dot is a button that goes to its pane.
const DOT_RADIUS: f32 = 7.0;
const DOT_SPACING: f32 = 24.0;
const DOT_MAX: usize = 8;
const GROUP_PAD_X: f32 = 7.0;
const GROUP_PAD_Y: f32 = 6.0;
const GROUP_GAP: f32 = 5.0;
const GROUP_RADIUS: CornerRadius = style::RADIUS_SMALL;
const OVERFLOW_W: f32 = 28.0;
/// Every row keeps this height for its dots, with or without panes.
const STRIP_H: f32 = DOT_RADIUS * 2.0 + GROUP_PAD_Y * 2.0;

fn with_alpha(c: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (c.a() as f32 * alpha) as u8)
}

/// Write the user's home folder as `~`.
fn abbreviate_home(path: &std::path::Path) -> String {
    static HOME: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(dirs::home_dir);
    match home.as_ref().and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        None => path.display().to_string(),
    }
}

pub enum SidebarAction {
    None,
    Activate,
    Rename,
    Delete,
    DragStart,
    DragEnd,
    /// A pane's dot was clicked.
    GoToPane(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneDot {
    pub id: u64,
    pub name: String,
    pub focused: bool,
    /// Its process ended with an error.
    pub failed: bool,
}

/// The panes of one window of the context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DotGroup {
    pub panes: Vec<PaneDot>,
    /// The window on screen now.
    pub is_active: bool,
}

pub struct SidebarRow<'a> {
    pub name: &'a str,
    pub root: &'a std::path::Path,
    /// Its place among the unparked contexts.
    pub index: Option<usize>,
    pub groups: &'a [DotGroup],
    pub is_active: bool,
    pub is_dragging: bool,
    pub any_dragging: bool,
    pub can_delete: bool,
}

/// Where each dot goes, from the strip's left edge.
struct DotLayout {
    /// Left edge, width, group, and how many of its dots are shown.
    groups: Vec<(f32, f32, usize, usize)>,
    hidden: usize,
    width: f32,
}

impl DotLayout {
    /// The most dots that fit `max_width`; the rest become "+N".
    fn measure(groups: &[DotGroup], max_width: f32) -> Option<Self> {
        let total: usize = groups.iter().map(|g| g.panes.len()).sum();
        (1..=total.min(DOT_MAX))
            .rev()
            .map(|shown| Self::with_shown(groups, shown, total))
            .find(|layout| layout.width <= max_width)
    }

    fn with_shown(groups: &[DotGroup], shown: usize, total: usize) -> Self {
        let mut left = shown;
        let mut x = 0.0;
        let mut out = Vec::new();
        for (index, group) in groups.iter().enumerate() {
            let count = group.panes.len().min(left);
            if count == 0 {
                continue;
            }
            left -= count;
            if !out.is_empty() {
                x += GROUP_GAP;
            }
            let width =
                (count - 1) as f32 * DOT_SPACING + DOT_RADIUS * 2.0 + GROUP_PAD_X * 2.0;
            out.push((x, width, index, count));
            x += width;
        }
        let hidden = total - shown;
        if hidden > 0 {
            x += style::SPACE_SM + OVERFLOW_W;
        }
        Self {
            groups: out,
            hidden,
            width: x,
        }
    }
}

struct RowGeometry {
    rect: Rect,
    gutter: Rect,
    title: (Pos2, std::sync::Arc<egui::Galley>),
    path: (Pos2, std::sync::Arc<egui::Galley>),
    close: Option<Rect>,
    /// Left edge and vertical center of the dots.
    dots: Option<(Pos2, DotLayout)>,
}

impl RowGeometry {
    fn measure(ui: &egui::Ui, row: &SidebarRow<'_>, origin: Pos2, width: f32) -> Self {
        let left = origin.x + ROW_INDENT + GUTTER_W;
        let right = origin.x + width - ROW_PAD_RIGHT;
        let close_left = row.can_delete.then_some(right - CLOSE_SLOT_W);
        let top = origin.y + ROW_PAD_V;
        let title = crate::ui::text::elided_galley(
            ui,
            row.name,
            egui::FontId::proportional(style::TEXT_SIDEBAR_TITLE),
            (close_left.unwrap_or(right) - left).max(0.0),
            crate::ui::text::Side::Trailing,
        );
        let title_h = title.size().y;
        let center = top + title_h / 2.0;
        let path_top = if close_left.is_some() {
            (top + title_h).max(center + CLOSE_SLOT_W / 2.0)
        } else {
            top + title_h
        };
        let lane = (right - left).max(0.0);
        let path = crate::ui::text::elided_galley(
            ui,
            &abbreviate_home(row.root),
            egui::FontId::proportional(style::TEXT_META),
            lane,
            crate::ui::text::Side::Leading,
        );
        let dots_top = path_top + path.size().y + TIER_GAP;
        let bottom = dots_top + STRIP_H + ROW_PAD_V;
        Self {
            rect: Rect::from_min_size(origin, Vec2::new(width, bottom - origin.y)),
            gutter: Rect::from_min_size(
                Pos2::new(origin.x + ROW_INDENT, top),
                Vec2::new(GUTTER_W, title_h),
            ),
            title: (Pos2::new(left, top), title),
            path: (Pos2::new(left, path_top), path),
            close: close_left.map(|x| {
                Rect::from_center_size(
                    Pos2::new(x + CLOSE_SLOT_W / 2.0, center),
                    Vec2::splat(CLOSE_SLOT_W),
                )
            }),
            dots: DotLayout::measure(row.groups, lane)
                .map(|layout| (Pos2::new(left, dots_top + STRIP_H / 2.0), layout)),
        }
    }
}

/// Draw the dots and sense clicks on them. Returns the pane clicked and
/// whether the pointer is over a dot.
fn show_dots(
    ui: &egui::Ui,
    id: Id,
    groups: &[DotGroup],
    origin: Pos2,
    layout: &DotLayout,
    colors: &Colors,
    alpha: f32,
) -> (Option<u64>, bool) {
    let mut clicked = None;
    let mut hovered = false;
    let painter = ui.painter();
    let ppp = painter.pixels_per_point();
    let cy = origin.y.round_to_pixel_center(ppp);
    for &(x, width, index, count) in &layout.groups {
        let group = &groups[index];
        let rect = Rect::from_min_size(
            Pos2::new(origin.x + x, cy - STRIP_H / 2.0),
            Vec2::new(width, STRIP_H),
        )
        .round_to_pixels(ppp);
        let stroke = if group.is_active {
            Stroke::new(1.5_f32, colors.text_secondary(colors.bg_sidebar))
        } else {
            Stroke::new(1.0_f32, colors.border)
        };
        let stroke = Stroke::new(stroke.width, with_alpha(stroke.color, alpha));
        painter.rect_filled(rect, GROUP_RADIUS, with_alpha(colors.bg_darkest, 0.3 * alpha));
        painter.rect_stroke(rect, GROUP_RADIUS, stroke, StrokeKind::Inside);

        for (position, pane) in group.panes.iter().take(count).enumerate() {
            let cx = origin.x
                + x
                + GROUP_PAD_X
                + DOT_RADIUS
                + position as f32 * DOT_SPACING;
            let center = Pos2::new(cx, cy).round_to_pixel_center(ppp);
            let color = if pane.failed {
                colors.danger
            } else if pane.focused {
                colors.text_primary
            } else {
                colors.text_dim
            };
            let radius = if pane.focused { 5.0 } else { 4.0 };
            painter.circle_filled(center, radius, with_alpha(color, alpha));

            let cell = Rect::from_center_size(center, Vec2::new(DOT_SPACING, STRIP_H));
            let hit = ui.interact(cell, id.with(("pane", pane.id)), Sense::click());
            hit.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    true,
                    format!("Go to pane {}", pane.name),
                )
            });
            let hit = hit.on_hover_text(if pane.failed {
                format!("{} · failed", pane.name)
            } else {
                pane.name.clone()
            });
            hovered |= hit.hovered();
            if hit.clicked() {
                clicked = Some(pane.id);
            }
        }
    }
    if layout.hidden > 0 {
        crate::ui::snap::text_snapped(
            painter,
            Pos2::new(origin.x + layout.width - OVERFLOW_W, cy),
            egui::Align2::LEFT_CENTER,
            format!("+{}", layout.hidden),
            egui::FontId::proportional(style::TEXT_META),
            with_alpha(colors.text_secondary(colors.bg_sidebar), alpha),
        );
    }
    (clicked, hovered)
}

impl SidebarRow<'_> {
    pub fn show(
        self,
        ui: &mut egui::Ui,
        id: Id,
        colors: &Colors,
    ) -> (SidebarAction, egui::Response) {
        let alpha = if self.is_dragging { 0.4_f32 } else { 1.0 };
        let geom = RowGeometry::measure(ui, &self, ui.cursor().min, ui.available_width());
        let (rect, _) = ui.allocate_exact_size(geom.rect.size(), Sense::hover());
        let response = ui.interact(rect, id, Sense::click_and_drag());
        // The name in full, even when the painted one is cut short.
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Button, true, self.is_active, self.name)
        });

        // Over a dot the row itself is not hovered, yet it stays lit.
        let hovered = response.hovered() || ui.rect_contains_pointer(rect);
        let fill = if self.is_active {
            colors.accent.gamma_multiply(0.14 * alpha)
        } else if hovered && !self.is_dragging {
            colors.bg_hover
        } else {
            Color32::TRANSPARENT
        };
        let background = colors.bg_sidebar.blend(fill);
        let card = rect.shrink2(Vec2::new(style::SPACE_XS, 0.0));
        if self.is_active && !self.is_dragging {
            paint_selection(ui.painter(), card, colors);
        } else if fill != Color32::TRANSPARENT {
            ui.painter()
                .rect_filled(selection_inset(card), style::RADIUS_SM, fill);
        }

        let secondary = with_alpha(colors.text_secondary(background), alpha);
        if let Some(index) = self.index.filter(|index| *index < 9) {
            paint_text_centered(
                ui,
                format!("{}", index + 1),
                egui::FontId::proportional(style::TEXT_HINT),
                secondary,
                geom.gutter.center(),
            );
        }
        let title_color = if self.is_active {
            with_alpha(colors.text_primary, alpha)
        } else {
            secondary
        };
        crate::ui::snap::galley_snapped(ui.painter(), geom.title.0, geom.title.1, title_color);
        let path_color = Surface { fill: background }.foreground(colors.text_dim, Role::SmallText);
        crate::ui::snap::galley_snapped(
            ui.painter(),
            geom.path.0,
            geom.path.1,
            with_alpha(path_color, alpha),
        );
        let (clicked_pane, over_dot) = match &geom.dots {
            Some((origin, layout)) => {
                show_dots(ui, id, self.groups, *origin, layout, colors, alpha)
            }
            None => (None, false),
        };

        let in_close = geom
            .close
            .is_some_and(|close| ui.rect_contains_pointer(close));
        if let Some(close) = geom.close.filter(|_| hovered && !self.is_dragging) {
            paint_text_centered(
                ui,
                "\u{2715}",
                egui::FontId::proportional(style::TEXT_TITLE),
                if in_close {
                    colors.text_primary
                } else {
                    colors.text_dim
                },
                close.center(),
            );
        }
        let cursor = if in_close || over_dot {
            Some(CursorIcon::PointingHand)
        } else if self.any_dragging && (hovered || self.is_dragging) {
            Some(CursorIcon::Grabbing)
        } else {
            hovered.then_some(CursorIcon::Grab)
        };
        if let Some(cursor) = cursor {
            ui.ctx().set_cursor_icon(cursor);
        }
        if in_close {
            response.clone().on_hover_text("Delete context");
        } else if !over_dot && !self.is_dragging {
            response.clone().on_hover_ui(|ui| {
                ui.label(self.name);
                ui.label(self.root.display().to_string());
            });
        }

        let action = if let Some(pane) = clicked_pane {
            SidebarAction::GoToPane(pane)
        } else if response.clicked() && in_close {
            SidebarAction::Delete
        } else if response.double_clicked() {
            SidebarAction::Rename
        } else if response.drag_started() {
            SidebarAction::DragStart
        } else if response.drag_stopped() {
            SidebarAction::DragEnd
        } else if response.clicked() {
            SidebarAction::Activate
        } else {
            SidebarAction::None
        };
        (action, response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(sizes: &[usize]) -> Vec<DotGroup> {
        let mut id = 0;
        sizes
            .iter()
            .map(|&n| DotGroup {
                panes: (0..n)
                    .map(|_| {
                        id += 1;
                        PaneDot {
                            id,
                            name: format!("pane {id}"),
                            focused: id == 1,
                            failed: false,
                        }
                    })
                    .collect(),
                is_active: false,
            })
            .collect()
    }

    #[test]
    fn dots_never_exceed_the_width_and_count_what_they_hide() {
        for sizes in [&[1][..], &[3], &[20], &[2, 1, 4], &[1; 12]] {
            let groups = groups(sizes);
            let total: usize = sizes.iter().sum();
            for width in [0.0, 60.0, 120.0, 220.0, 380.0] {
                let Some(layout) = DotLayout::measure(&groups, width) else {
                    continue;
                };
                assert!(layout.width <= width, "{sizes:?} at {width}");
                let shown: usize = layout.groups.iter().map(|g| g.3).sum();
                assert_eq!(shown + layout.hidden, total);
            }
        }
        assert!(DotLayout::measure(&[], 300.0).is_none());
    }

    #[test]
    fn a_row_takes_exactly_the_width_it_is_offered() {
        let groups = groups(&[20, 3]);
        let colors = Colors::from_config(&Default::default());
        for width in [100.0, 140.0, 220.0, 400.0] {
            let ctx = egui::Context::default();
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_max_width(width);
                let (_, response) = SidebarRow {
                    name: "A context with a name that is far too long to fit",
                    root: std::path::Path::new("/a/very/long/path/to/some/project/folder"),
                    index: Some(0),
                    groups: &groups,
                    is_active: true,
                    is_dragging: false,
                    any_dragging: false,
                    can_delete: true,
                }
                .show(ui, Id::new("row"), &colors);
                assert!((response.rect.width() - width).abs() < 0.5);
            });
        }
    }
}
