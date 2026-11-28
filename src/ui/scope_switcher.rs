//! Scope icons at the right end of a picker's search box: one per scope, the
//! active one lit, each a clickable Tab with its scope name as tooltip and
//! accessible name. Tab and Shift+Tab are picker keys handled by the owner;
//! the search field stays the only keyboard focus stop, so the icons never
//! take focus. Input and scope state belong to the caller.

use super::foreground::{Role, Surface};
use super::hints::HintGroup;
use super::layout_report::Capture;
use super::provenance::{ProvenanceKind, paint_provenance_icon};
use super::{style, text_field, theme::Colors};
use egui::{
    Color32, CursorIcon, Painter, Pos2, Rect, Sense, Shape, Stroke, Ui, UiBuilder, WidgetInfo,
    WidgetType, accesskit, pos2, vec2,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScopeIcon {
    /// A terminal prompt: chevron and line.
    Commands,
    /// A document.
    Files,
    /// The robot head the pane header uses for agent provenance.
    Agents,
    /// A globe.
    AllNotes,
    /// A folder.
    CurrentProject,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ScopeChoice<'a> {
    pub label: &'a str,
    pub icon: ScopeIcon,
}

pub(crate) struct ScopeSwitcher<'a> {
    choices: &'a [ScopeChoice<'a>],
    active: usize,
}

/// Gap between icons, and the icon's inset from the field's right edge.
const GAP: f32 = style::SPACE_XS;
const INSET: f32 = style::SPACE_XS / 2.0;
/// The glyph's share of its icon cell.
const GLYPH_FRACTION: f32 = 0.62;

impl<'a> ScopeSwitcher<'a> {
    pub(crate) fn new(choices: &'a [ScopeChoice<'a>], active: usize) -> Self {
        debug_assert!(choices.len() >= 2 && active < choices.len());
        Self { choices, active }
    }

    /// The scope Tab moves to, lowercase, for the footer hint.
    pub(crate) fn next_label(&self) -> String {
        self.choices[(self.active + 1) % self.choices.len()]
            .label
            .to_lowercase()
    }

    /// The footer hint naming where Tab goes next.
    pub(crate) fn tab_hint(next: &'a str) -> HintGroup<'a> {
        HintGroup::new(&["tab"], next)
    }

    fn side(ui: &Ui) -> f32 {
        text_field::field_height(ui) - INSET * 2.0
    }

    fn strip_width(&self, ui: &Ui) -> f32 {
        let count = self.choices.len() as f32;
        Self::side(ui) * count + GAP * (count - 1.0)
    }

    /// How far from the field's right edge its text must stop, so typed text
    /// never runs under the icons. Pass it to `TextField::end_inset`.
    pub(crate) fn end_inset(&self, ui: &Ui) -> f32 {
        INSET + self.strip_width(ui) + style::SPACE_SM
    }

    /// Paint the icons inside `field`, the rect the search box drew. Returns
    /// the index chosen by pointer or accessibility activation.
    pub(crate) fn show(self, ui: &mut Ui, field: Rect, colors: &Colors) -> Option<usize> {
        let backdrop = colors.bg_active;
        let side = Self::side(ui);
        let strip = Rect::from_min_size(
            pos2(
                field.right() - INSET - self.strip_width(ui),
                field.center().y - side / 2.0,
            ),
            vec2(self.strip_width(ui), side),
        );
        let capture = Capture::begin(ui.painter(), "scope_switcher");
        let mut chosen = None;
        // A child, not a scope: the field already allocated this space, and a
        // scope would move the caller's cursor back up to the strip.
        let mut icons = ui.new_child(UiBuilder::new().id_salt("scope_icons").max_rect(strip));
        {
            let ui = &mut icons;
            {
                ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
                    node.set_role(accesskit::Role::TabList);
                    node.set_label("Scope");
                });
                for (index, choice) in self.choices.iter().enumerate() {
                    let cell = Rect::from_min_size(
                        pos2(strip.left() + (side + GAP) * index as f32, strip.top()),
                        vec2(side, side),
                    );
                    let response = ui
                        .interact(
                            cell,
                            ui.id().with(("scope", index)),
                            Sense::CLICK | Sense::DRAG,
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(choice.label);
                    response.widget_info(|| {
                        WidgetInfo::labeled(WidgetType::Button, true, choice.label)
                    });
                    ui.ctx().accesskit_node_builder(response.id, |node| {
                        node.set_role(accesskit::Role::Tab);
                        node.set_selected(index == self.active);
                    });
                    let (fill, preferred) = if index == self.active {
                        (colors.accent.gamma_multiply(0.25), colors.accent)
                    } else if response.is_pointer_button_down_on() {
                        (
                            colors.text_primary.gamma_multiply(0.16),
                            colors.text_primary,
                        )
                    } else if response.hovered() {
                        (
                            colors.text_primary.gamma_multiply(0.10),
                            colors.text_primary,
                        )
                    } else {
                        (Color32::TRANSPARENT, colors.text_dim)
                    };
                    let color = glyph_color(backdrop, fill, preferred);
                    let painter = ui.painter();
                    painter.rect_filled(cell, style::radius_fit(cell), fill);
                    let size = (side * GLYPH_FRACTION).round();
                    paint_icon(
                        painter,
                        Rect::from_center_size(cell.center(), vec2(size, size)),
                        choice.icon,
                        color,
                    );
                    if response.clicked() && index != self.active {
                        chosen = Some(index);
                    }
                }
            }
        }
        if ui.is_rect_visible(field) {
            capture.finish(ui.painter(), field, backdrop, vec![], vec![]);
        }
        chosen
    }
}

/// The icon color over its painted fill, resolved to clear the control-mark
/// contrast minimum.
pub(crate) fn glyph_color(backdrop: Color32, fill: Color32, preferred: Color32) -> Color32 {
    Surface::over(backdrop, fill).foreground(preferred, Role::ControlMark)
}

fn paint_icon(painter: &Painter, rect: Rect, icon: ScopeIcon, color: Color32) {
    let size = rect.width().min(rect.height());
    let stroke = Stroke::new((size * 0.1).max(1.0), color);
    let at = |x: f32, y: f32| rect.min + vec2(x, y) * (size / 16.0);
    let line = |points: &[Pos2]| painter.add(Shape::line(points.to_vec(), stroke));
    match icon {
        ScopeIcon::Commands => {
            line(&[at(3.0, 4.0), at(7.5, 8.0), at(3.0, 12.0)]);
            line(&[at(9.0, 12.0), at(13.5, 12.0)]);
        }
        ScopeIcon::Files => {
            // A portrait page with a folded top-right corner.
            painter.add(Shape::closed_line(
                vec![
                    at(3.5, 1.0),
                    at(9.5, 1.0),
                    at(12.5, 4.0),
                    at(12.5, 15.0),
                    at(3.5, 15.0),
                ],
                stroke,
            ));
            line(&[at(9.5, 1.0), at(9.5, 4.0), at(12.5, 4.0)]);
        }
        ScopeIcon::Agents => paint_provenance_icon(painter, rect, ProvenanceKind::Agent, color),
        ScopeIcon::AllNotes => {
            let radius = size * 0.5 - stroke.width * 0.5;
            painter.circle_stroke(rect.center(), radius, stroke);
            line(&[
                pos2(rect.center().x - radius, rect.center().y),
                pos2(rect.center().x + radius, rect.center().y),
            ]);
            let meridian: Vec<Pos2> = (0..=24)
                .map(|step| {
                    let angle = std::f32::consts::TAU * step as f32 / 24.0;
                    pos2(
                        rect.center().x + radius * 0.42 * angle.cos(),
                        rect.center().y + radius * angle.sin(),
                    )
                })
                .collect();
            line(&meridian);
        }
        ScopeIcon::CurrentProject => {
            painter.add(Shape::closed_line(
                vec![
                    at(1.0, 2.5),
                    at(6.0, 2.5),
                    at(7.5, 4.5),
                    at(15.0, 4.5),
                    at(15.0, 13.5),
                    at(1.0, 13.5),
                ],
                stroke,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHOICES: &[ScopeChoice] = &[
        ScopeChoice {
            label: "Commands",
            icon: ScopeIcon::Commands,
        },
        ScopeChoice {
            label: "Files",
            icon: ScopeIcon::Files,
        },
        ScopeChoice {
            label: "Agents",
            icon: ScopeIcon::Agents,
        },
    ];

    #[test]
    fn next_label_names_where_tab_goes_lowercase_and_wraps() {
        let next = |active| ScopeSwitcher::new(CHOICES, active).next_label();
        assert_eq!(
            [next(0), next(1), next(2)],
            ["files".to_string(), "agents".into(), "commands".into()]
        );
    }

    #[test]
    fn icons_clear_control_mark_contrast_on_every_preset_in_every_state() {
        use crate::ui::{theme, theme::contrast, theme::luminance};
        for name in theme::preset_names() {
            let colors = Colors::from_config(&theme::preset_colors(name).unwrap());
            let states = [
                (colors.accent.gamma_multiply(0.25), colors.accent),
                (
                    colors.text_primary.gamma_multiply(0.16),
                    colors.text_primary,
                ),
                (
                    colors.text_primary.gamma_multiply(0.10),
                    colors.text_primary,
                ),
                (Color32::TRANSPARENT, colors.text_dim),
            ];
            for (fill, preferred) in states {
                let color = glyph_color(colors.bg_active, fill, preferred);
                let ground = colors.bg_active.blend(fill);
                let ratio = contrast(luminance(color), luminance(ground));
                assert!(
                    ratio >= Role::ControlMark.minimum(),
                    "{name}: {ratio:.2} for {preferred:?}"
                );
            }
        }
    }
}
