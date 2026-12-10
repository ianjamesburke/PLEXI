//! A row of mutually exclusive choices, all visible at once (stint 2038).
//! Each choice is a Ghost [`KitButton`] and the picked one is `selected`,
//! the kit's "active member of a group". egui's `selectable_value` is the
//! library equivalent, but raw egui buttons are banned in favour of the kit
//! (clippy `disallowed-methods`). A single choice draws as a caption: a
//! one-button control offers nothing to pick. Keys belong to the owner,
//! which moves the pick with [`Segmented::step`].

use super::button::{ButtonKind, KitButton};
use super::layout_report::Action;
use super::{style, theme::Colors};

pub(crate) struct Segmented<'a> {
    id: egui::Id,
    labels: &'a [&'a str],
}

impl<'a> Segmented<'a> {
    pub(crate) fn new(id: impl std::hash::Hash, labels: &'a [&'a str]) -> Self {
        Self {
            id: egui::Id::new(id),
            labels,
        }
    }

    /// `picked` moved by `delta`, held inside the choices.
    pub(crate) fn step(&self, picked: usize, delta: isize) -> usize {
        picked
            .saturating_add_signed(delta)
            .min(self.labels.len().saturating_sub(1))
    }

    fn button(&self, index: usize, picked: usize, colors: &Colors) -> KitButton<'a> {
        KitButton::new(self.labels[index], colors)
            .kind(ButtonKind::Ghost)
            .selected(index == picked)
            // Keys belong to the owner; a focused member would take egui's
            // own Space or Enter click, which no owner guard sees.
            .focusable(false)
    }

    /// The row's width on one line, measured as it paints.
    pub(crate) fn natural_width(&self, ui: &egui::Ui, colors: &Colors) -> f32 {
        match self.labels {
            [] => 0.0,
            [one] => caption_galley(ui, one, colors).size().x,
            many => {
                (0..many.len())
                    .map(|index| self.button(index, 0, colors).natural_width(ui))
                    .sum::<f32>()
                    + style::SPACE_XS * (many.len() - 1) as f32
            }
        }
    }

    /// Draw the row; a click moves `picked`. Returns each member as an
    /// action for the surface's layout report.
    pub(crate) fn show(
        self,
        ui: &mut egui::Ui,
        picked: &mut usize,
        colors: &Colors,
    ) -> Vec<Action> {
        if let [one] = self.labels {
            let galley = caption_galley(ui, one, colors);
            ui.label(galley);
            return Vec::new();
        }
        let mut actions = Vec::new();
        // The caller's row sets the layout, so the members share its
        // baseline with the buttons beside them.
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.x = style::SPACE_XS;
            for index in 0..self.labels.len() {
                let id = self.id.with(index);
                let button = self.button(index, *picked, colors);
                let response = ui
                    .scope_builder(egui::UiBuilder::new().id(id), |ui| ui.add(button))
                    .inner;
                if response.clicked() && *picked != index {
                    log::info!("ui: segmented {:?} picked {}", self.id, self.labels[index]);
                    *picked = index;
                }
                actions.push(Action {
                    id: format!("segment_{index}"),
                    name: self.labels[index].into(),
                    painted_label: self.labels[index].into(),
                    hit: response.rect,
                    minimum: egui::Vec2::splat(style::BUTTON_H_MD),
                    inactive: false,
                });
            }
        });
        actions
    }
}

fn caption_galley(ui: &egui::Ui, text: &str, colors: &Colors) -> std::sync::Arc<egui::Galley> {
    egui::WidgetText::from(
        egui::RichText::new(text)
            .size(style::TEXT_HINT)
            .color(colors.text_dim),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    )
}
