//! Pane header geometry shared by terminal, plugin, portal and tabbed callers.
//! The leading state glyph is authoritative: a narrow header never adds a
//! second copy. Provenance becomes a named icon before shrinking the title.

use super::{badge, bounded, style, theme::Colors};
use egui::{Color32, Galley, Rect};
use std::sync::Arc;

pub(crate) const OUTSIDE_LABEL: &str = "Outside workspace";
const OUTSIDE_TEXT: &str = "outside workspace";

/// One header-right pip for a direct child agent (stint 2199): the child's
/// shown state (its own folded with its subtree roll-up) and a hover peek.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ChildPip {
    pub pane_id: u64,
    pub state: plexi_protocol::AgentState,
    pub peek: String,
}

pub(crate) struct Labels<'a> {
    pub children: &'a [ChildPip],
    pub outside: bool,
    pub waiting: Option<&'a str>,
    pub provenance: Option<&'a str>,
    pub state: Option<(&'a str, Color32)>,
}

struct Item {
    id: &'static str,
    rect: Rect,
    galley: Option<Arc<Galley>>,
    color: Color32,
}

/// Chip width for a label of `text_width` (0 for the arrow-only compact form): equal side
/// padding, and the fixed arrow gap only when there is text.
fn outside_chip_width(text_width: f32) -> f32 {
    let gap = if text_width > 0.0 { style::CHIP_ICON_GAP } else { 0.0 };
    (2.0 * style::CHIP_PAD_H + style::CHIP_ARROW + gap + text_width).max(style::PANE_HEADER_CHIP_HEIGHT)
}

/// Painted north-east arrow filling a `CHIP_ARROW` square centered on `center`.
fn paint_arrow(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let half = style::CHIP_ARROW / 2.0;
    let stroke = egui::Stroke::new(1.2_f32, color);
    let tail = center + egui::vec2(-half, half);
    let tip = center + egui::vec2(half, -half);
    painter.line_segment([tail, tip], stroke);
    painter.line_segment([tip, tip + egui::vec2(-half * 1.2, 0.0)], stroke);
    painter.line_segment([tip, tip + egui::vec2(0.0, half * 1.2)], stroke);
}

/// Text and arrow are centered on the glyph ink (not the line box), so the arrow reads as
/// aligned with the words. Arrow-and-text content is centered in the chip, so left and right padding are equal.
fn paint_outside_chip(ui: &mut egui::Ui, item: &Item, backdrop: Color32) {
    let fill = Color32::from_rgba_unmultiplied(item.color.r(), item.color.g(), item.color.b(), 28);
    let fg = super::foreground::Surface::over(backdrop, fill).foreground(item.color, super::foreground::Role::SmallText);
    let rect = item.rect;
    ui.painter().rect_filled(rect, style::RADIUS_BADGE, fill);
    let text_width = item.galley.as_ref().map_or(0.0, |g| g.size().x);
    let gap = if text_width > 0.0 { style::CHIP_ICON_GAP } else { 0.0 };
    let content = style::CHIP_ARROW + gap + text_width;
    let left = rect.center().x - content / 2.0;
    paint_arrow(ui.painter(), egui::pos2(left + style::CHIP_ARROW / 2.0, rect.center().y), fg);
    if let Some(galley) = item.galley.as_ref().filter(|g| !g.is_empty()) {
        let pos = egui::pos2(left + style::CHIP_ARROW + gap, rect.center().y - galley.mesh_bounds.center().y);
        ui.painter().add(egui::epaint::TextShape::new(pos, galley.clone(), fg));
    }
}

pub(crate) struct PaneHeader {
    pub text: Rect,
    items: Vec<Item>,
}

pub(crate) struct HeaderSelect<'a, T> {
    pub name: &'static str,
    pub current: T,
    pub options: &'a [(T, &'static str)],
    pub enabled: bool,
}

impl PaneHeader {
    /// Reserve the whole band before the view gets its content viewport.
    /// Give tabs and attention their own row when a full picker would crowd them.
    /// The returned rectangle is the only region available for tab gestures.
    pub fn select<T: Copy + PartialEq>(
        ui: &mut egui::Ui,
        pane_id: u64,
        tabs: usize,
        state: Option<&plexi_protocol::AgentState>,
        colors: &Colors,
        select: HeaderSelect<'_, T>,
    ) -> (Rect, Option<T>) {
        let HeaderSelect {
            name,
            current,
            options,
            enabled,
        } = select;
        let font = super::theme::font_medium(style::TEXT_CAPTION);
        let measure = |label: &str| {
            ui.painter()
                // layout-raw: src/ui/pane_header.rs: Measure the caption and all modes before budgeting the shared tab strip.
                .layout_no_wrap(label.into(), font.clone(), Color32::PLACEHOLDER)
        };
        let caption = measure(name);
        let chrome = 2.0 * style::SPACE_SM + style::PANE_HEADER_GLYPH + style::SPACE_XS;
        let trigger = options
            .iter()
            .map(|(_, label)| measure(label).size().x)
            .fold(0.0, f32::max)
            .ceil()
            + chrome;
        let caption_w = caption.size().x.ceil() + style::SPACE_SM;
        let mut title = Rect::from_min_size(
            ui.cursor().min,
            egui::vec2(ui.available_width(), style::PANE_HEADER_HEIGHT),
        );
        let mut band = title;
        let inset = style::PANE_CONTENT_INSET;
        // Budget an extra title lane for the active tab's state badge.
        let lanes = tabs.max(1) + usize::from(tabs > 1);
        let mut stacked = title.width()
            < trigger + caption_w + 2.0 * inset + style::PANE_HEADER_TITLE_MIN * lanes as f32;
        if !stacked && tabs == 1 && matches!(state, Some(plexi_protocol::AgentState::NeedsYou))
            && super::activity::attention(ui.ctx()).alpha > 0.0
        {
            // The inline picker leaves row.text up to its caption gap. Keep
            // the solo pip, title minimum and full state slot inside that lane.
            let available = title.width() - inset - trigger - caption_w - style::SPACE_SM;
            let leading = inset + style::PANE_HEADER_GLYPH;
            if let Some(label) = super::activity::escalation_label(state, false) {
                let galley = badge::badge_galley(ui, label, Color32::PLACEHOLDER);
                let required = leading + style::SPACE_SM + style::PANE_HEADER_TITLE_MIN
                    + style::SPACE_XS + badge::badge_size(galley.size()).x + inset;
                stacked = available < required;
                if stacked {
                    static REFLOW: std::sync::Once = std::sync::Once::new();
                    REFLOW.call_once(|| log::info!("ui: stacked header picker to retain attention badge"));
                }
            }
        }
        let mut controls = title;
        if stacked {
            controls = title.translate(egui::vec2(0.0, title.height()));
            band.set_bottom(controls.bottom());
        }
        let bounds = controls.shrink2(egui::vec2(inset, 0.0));
        let selected = options
            .iter()
            .find(|(value, _)| *value == current)
            .map_or(name, |(_, label)| *label);
        let room = bounds.width() - style::SPACE_SM;
        let (label, width) = if room >= trigger {
            (selected, trigger)
        } else if room >= caption.size().x.ceil() + chrome {
            (name, caption.size().x.ceil() + chrome)
        } else {
            ("…", measure("…").size().x.ceil() + chrome)
        };
        let mut capture = super::layout_report::Capture::begin(ui.painter(), "pane_header_control");
        let spacing = std::mem::take(&mut ui.spacing_mut().item_spacing.y);
        ui.advance_cursor_after_rect(band);
        ui.spacing_mut().item_spacing.y = spacing;
        let mut header = ui.new_child(egui::UiBuilder::new().max_rect(band));
        header.set_opacity(1.0);
        let bg = colors.pane_header_bg();
        header.painter().rect_filled(band, 0.0, bg);
        let slots = [
            bounded::Slot {
                id: "trigger",
                width,
                compact: None,
                required: true,
            },
            bounded::Slot {
                id: "caption",
                width: caption.size().x.ceil(),
                compact: None,
                required: false,
            },
        ];
        let Ok(row) = bounded::allocate(bounds, 0.0, style::SPACE_SM, &slots) else {
            return (title, None);
        };
        if !stacked {
            title.set_right(row.text.right());
        }
        let mut child = header.new_child(
            egui::UiBuilder::new()
                .id_salt(("header_select", pane_id))
                .max_rect(row.slots[0].rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        if !enabled {
            child.disable();
        }
        let mut value = current;
        let mut response = super::dropdown::select_with_width(
            &mut child,
            name,
            label,
            &mut value,
            || options.iter().copied(),
            colors,
            Some(width),
        );
        if label == selected && row.slots[1].presentation == bounded::Presentation::Full {
            let rect = row.slots[1].rect;
            capture.text_slot("caption", &caption, rect);
            let caption = header.place(
                rect,
                egui::Label::new(
                    egui::RichText::new(name)
                        .font(font)
                        .color(colors.text_secondary(bg)),
                )
                .selectable(false)
                .extend(),
            );
            response = response.labelled_by(caption.id);
        }
        let active = child.is_enabled();
        if !active {
            egui::Popup::close_id(ui.ctx(), response.id.with("popup"));
        }
        let choice = (active && response.changed()).then_some(value);
        let action = super::layout_report::Action {
            id: "mode".into(),
            name: name.into(),
            painted_label: label.into(),
            hit: response.rect,
            minimum: egui::vec2(width, style::PANE_HEADER_HEIGHT),
            inactive: !active,
        };
        response.on_hover_text(format!("{name}: {selected}"));
        capture.finish(ui.painter(), band, bg, vec![action], vec![]);
        (title, choice)
    }

    pub fn measure(
        ui: &egui::Ui,
        bar: Rect,
        leading: f32,
        labels: &Labels<'_>,
        colors: &Colors,
    ) -> Self {
        let right = (bar.right() - style::PANE_CONTENT_INSET).max(bar.left());
        let bounds = Rect::from_min_max(
            egui::pos2(
                (bar.left() + leading + style::SPACE_SM).min(right),
                bar.top(),
            ),
            egui::pos2(right, bar.bottom()),
        );
        let make = |text: &str| {
            ui.painter()
                .layout_no_wrap(text.into(), badge::badge_font(), Color32::PLACEHOLDER)
        };
        let outside = labels.outside.then(|| make(OUTSIDE_TEXT));
        let compact = labels.outside.then(|| make(""));
        let state = labels.state.map(|(label, _)| make(label));
        let waiting = labels.waiting.map(make);
        let candidates = [
            ("children", None, colors.text_dim),
            ("outside", outside, colors.zoom_needs),
            (
                "state",
                state,
                labels.state.map_or(colors.text_dim, |(_, color)| color),
            ),
            ("waiting", waiting, colors.status_badge_color(colors.accent)),
            (
                "provenance",
                None,
                colors.text_secondary(colors.pane_header_bg()),
            ),
        ];
        let slots: Vec<_> = candidates
            .iter()
            .filter_map(|(id, galley, _)| {
                let width = galley
                    .as_ref()
                    .map(|g| if *id == "outside" { outside_chip_width(g.size().x) } else { badge::badge_size(g.size()).x })
                    .or_else(|| {
                        (*id == "provenance" && labels.provenance.is_some())
                            .then_some(style::PROVENANCE_ICON_SIZE)
                    })
                    .or_else(|| {
                        (*id == "children" && !labels.children.is_empty())
                            .then_some(labels.children.len() as f32 * style::PANE_HEADER_GLYPH)
                    })?;
                Some(bounded::Slot {
                    id,
                    width,
                    compact: compact
                        .as_ref()
                        .filter(|_| *id == "outside")
                        .map(|_| outside_chip_width(0.0)),
                    required: false,
                })
            })
            .collect();
        let Ok(row) = bounded::allocate(
            bounds,
            style::PANE_HEADER_TITLE_MIN,
            style::SPACE_XS,
            &slots,
        ) else {
            log::info!("ui: insufficient pane header space");
            return Self {
                text: Rect::from_min_size(bar.min, egui::Vec2::ZERO),
                items: Vec::new(),
            };
        };
        let mut items = Vec::new();
        for slot in row.slots {
            if slot.presentation == bounded::Presentation::Hidden {
                continue;
            }
            let Some((_, galley, color)) = candidates.iter().find(|(id, _, _)| *id == slot.id)
            else {
                continue;
            };
            let galley = if slot.presentation == bounded::Presentation::Compact {
                compact.clone()
            } else {
                galley.clone()
            };
            let height = style::PANE_HEADER_CHIP_HEIGHT;
            let Some(rect) = bounded::centered_text(
                slot.rect,
                slot.rect.center().x,
                egui::vec2(slot.rect.width(), height),
            ) else {
                continue;
            };
            let rect = if slot.id == "children" {
                rect
            } else if galley.is_none() {
                super::provenance::provenance_icon_rect(rect, rect.right())
            } else {
                rect
            };
            items.push(Item {
                id: slot.id,
                rect,
                galley,
                color: *color,
            });
        }
        Self {
            text: row.text,
            items,
        }
    }

    #[cfg(test)]
    pub fn outside(&self) -> Option<Rect> {
        self.items.iter().find(|item| item.id == "outside").map(|item| item.rect)
    }

    pub fn record_slots(&self, capture: &mut super::layout_report::Capture) {
        for item in &self.items {
            if let Some(galley) = item.galley.as_ref().filter(|g| !g.is_empty()) {
                capture.text_slot(item.id, galley, item.rect);
            }
        }
    }

    /// Paints the measured items; returns the child whose pip was clicked.
    pub fn paint(
        &self,
        ui: &mut egui::Ui,
        labels: &Labels<'_>,
        pane_id: u64,
        backdrop: Color32,
        colors: &Colors,
    ) -> Option<u64> {
        let mut clicked = None;
        for item in &self.items {
            if item.id == "children" {
                clicked = paint_child_pips(ui, item.rect, labels.children, colors).or(clicked);
            } else if item.id == "outside" {
                paint_outside_chip(ui, item, backdrop);
                ui.interact(
                    item.rect,
                    egui::Id::new(("outside", pane_id)),
                    egui::Sense::hover(),
                )
                .on_hover_text(OUTSIDE_LABEL);
            } else if let Some(galley) = &item.galley {
                let alpha = 36;
                badge::paint_badge(
                    ui.painter(),
                    item.rect,
                    galley.clone(),
                    Color32::from_rgba_unmultiplied(
                        item.color.r(),
                        item.color.g(),
                        item.color.b(),
                        alpha,
                    ),
                    item.color,
                    backdrop,
                );
            } else if let Some(label) = labels.provenance {
                super::provenance::paint_provenance_icon(
                    ui.painter(),
                    item.rect,
                    super::provenance::provenance_kind(label),
                    item.color,
                );
                ui.ctx().data_mut(|d| {
                    d.insert_temp(egui::Id::new(("provenance_icon_rect", pane_id)), item.rect)
                });
                ui.interact(
                    item.rect,
                    egui::Id::new(("provenance_icon", pane_id)),
                    egui::Sense::hover(),
                )
                .on_hover_text(super::provenance::provenance_tooltip(label));
            }
        }
        clicked
    }
}

/// One dot per direct child, left to right in spawn order, each a click
/// target that peeks the child's last lines on hover.
fn paint_child_pips(
    ui: &mut egui::Ui,
    rect: Rect,
    children: &[ChildPip],
    colors: &Colors,
) -> Option<u64> {
    let time = ui.input(|i| i.time);
    let mut clicked = None;
    for (index, child) in children.iter().enumerate() {
        let cell = Rect::from_min_size(
            egui::pos2(rect.left() + index as f32 * style::PANE_HEADER_GLYPH, rect.top()),
            egui::vec2(style::PANE_HEADER_GLYPH, rect.height()),
        );
        let color = super::activity::dot_color_from_time(&child.state, colors, time, index);
        super::activity::paint_pip(
            ui.painter(),
            cell.center(),
            style::PANE_HEADER_PIP_RADIUS,
            Some(&child.state),
            color,
        );
        let id = egui::Id::new(("child_pip", child.pane_id));
        // layout-raw: src/ui/pane_header.rs: Each child pip is a fixed glyph cell inside the bounded children slot PaneHeader measured; screenshot_agent_children_tabs_nubs_and_header_pips renders it at three widths in Dawn and Dusk.
        let response = ui.interact(cell, id, egui::Sense::click()).on_hover_text(&child.peek);
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &child.peek)
        });
        ui.ctx()
            .data_mut(|d| d.insert_temp(egui::Id::new(("child_pip_rect", child.pane_id)), cell));
        if response.clicked() {
            clicked = Some(child.pane_id);
        }
    }
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_header_collapses_provenance_before_title_and_never_duplicates_state() {
        let ctx = egui::Context::default();
        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            for width in [0.0, 30.0, 80.0, 160.0, 240.0, 400.0] {
                let bar = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 24.0));
                let layout = PaneHeader::measure(
                    ui,
                    bar,
                    24.0,
                    &Labels {
                        children: &[],
                        outside: true,
                        waiting: Some("3 results"),
                        provenance: Some("human"),
                        state: Some(("NEEDS YOU", colors.state_needs_you)),
                    },
                    &colors,
                );
                assert!(bar.contains_rect(layout.text));
                for item in &layout.items {
                    assert!(bar.contains_rect(item.rect));
                }
                if width == 160.0 {
                    assert!(layout.text.width() >= style::PANE_HEADER_TITLE_MIN);
                    assert_eq!(layout.items[0].id, "outside");
                    assert_eq!(layout.items[0].galley.as_ref().unwrap().text(), "", "compact outside chip is arrow-only");
                    assert!(!layout.items.iter().any(|item| item.id == "state"));
                }
            }
        });
    }
}
