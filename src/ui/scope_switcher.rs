//! Scope icons at the right end of a picker's search box, or of Quick Note's
//! destination line: one per scope, the active one lit, each a clickable Tab
//! with its scope name as tooltip and accessible name. Tab and Shift+Tab are
//! picker keys handled by the owner; the text field stays the only keyboard
//! focus stop, so the icons never take focus. Input and scope state belong to
//! the caller.

use super::foreground::{Role, Surface};
use super::hints::HintGroup;
use super::layout_report::Capture;
use super::provenance::{ProvenanceKind, paint_provenance_icon};
use super::{style, text_field, theme::Colors};
use egui::{
    Color32, CursorIcon, Painter, Rect, Sense, Ui, UiBuilder, WidgetInfo, WidgetType, accesskit,
    pos2, vec2,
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
    /// A folder with book spines, the icon font's folder library.
    OtherContexts,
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

/// Gap between icons.
const GAP: f32 = style::SPACE_XS;
/// Space between the icon cells and the field border above and below.
const INSET_Y: f32 = 3.0;
/// Space between the last cell and the field's right edge. Larger than
/// `INSET_Y` because glyphs sit inset in their cells and the field end is
/// rounded; the ink then clears the border by about as much as it does above.
const INSET_X: f32 = 6.0;
/// The glyph's share of its icon cell.
const GLYPH_FRACTION: f32 = 0.72;
/// Font size of a glyph icon, per point of its glyph box.
const GLYPH_FONT_SIZE_FRACTION: f32 = 1.2;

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
        text_field::field_height(ui) - INSET_Y * 2.0
    }

    fn strip_width(&self, ui: &Ui) -> f32 {
        let count = self.choices.len() as f32;
        Self::side(ui) * count + GAP * (count - 1.0)
    }

    /// How far from the field's right edge its text must stop, so typed text
    /// never runs under the icons. Pass it to `TextField::end_inset`.
    pub(crate) fn end_inset(&self, ui: &Ui) -> f32 {
        INSET_X + self.strip_width(ui) + style::SPACE_SM
    }

    /// Paint the icons inside `field`, the rect the owner drew, over its
    /// `backdrop` fill. Returns the index chosen by pointer or accessibility
    /// activation.
    pub(crate) fn show(
        self,
        ui: &mut Ui,
        field: Rect,
        backdrop: Color32,
        colors: &Colors,
    ) -> Option<usize> {
        let side = Self::side(ui);
        let strip = Rect::from_min_size(
            pos2(
                field.right() - INSET_X - self.strip_width(ui),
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
                    // The click target tiles the strip and fills the field's
                    // height, so the inset highlight stays a comfortable target.
                    let hit = cell.expand2(vec2(GAP / 2.0, INSET_Y));
                    let response = ui
                        // layout-raw: src/ui/scope_switcher.rs: Scope icons are square hit cells placed from the search box's rect inside its reserved end inset; the palette and Notes fixtures assert every cell stays inside the box and typed text stops before the first.
                        .interact(
                            hit,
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
    Surface::over(backdrop, fill).foreground(preferred, Role::SmallText)
}

/// The Nerd Font glyph for an icon; the agent robot is the shared
/// provenance drawing instead.
fn glyph(icon: ScopeIcon) -> Option<char> {
    match icon {
        ScopeIcon::Commands => Some('\u{ea85}'),
        ScopeIcon::Files => Some('\u{ea7b}'),
        ScopeIcon::AllNotes => Some('\u{eb01}'),
        ScopeIcon::CurrentProject => Some('\u{ea83}'),
        ScopeIcon::OtherContexts => Some('\u{ebdf}'),
        ScopeIcon::Agents => None,
    }
}

fn paint_icon(painter: &Painter, rect: Rect, icon: ScopeIcon, color: Color32) {
    match glyph(icon) {
        Some(glyph) => {
            super::snap::glyph_ink_centered(
                painter,
                rect.center(),
                glyph,
                egui::FontId::proportional(GLYPH_FONT_SIZE_FRACTION * rect.height()),
                color,
            );
        }
        None => paint_provenance_icon(painter, rect, ProvenanceKind::Agent, color),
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
    fn icons_clear_small_text_contrast_on_every_preset_in_every_state() {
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
                    ratio >= Role::SmallText.minimum(),
                    "{name}: {ratio:.2} for {preferred:?}"
                );
            }
        }
    }
}
