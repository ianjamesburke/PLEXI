// layout-gap: no layout-report matrix yet
use crate::ui::shortcuts;
use crate::ui::style;
use crate::ui::theme::Colors;
use std::ops::Range;

#[derive(Clone, Copy)]
pub(crate) struct HintGroup<'a> {
    combos: HintCombos<'a>,
    label: &'a str,
}

#[derive(Clone, Copy)]
enum HintCombos<'a> {
    One(&'a [&'a str]),
}

impl<'a> HintGroup<'a> {
    pub(crate) fn new(keys: &'a [&'a str], label: &'a str) -> Self {
        Self {
            combos: HintCombos::One(keys),
            label,
        }
    }



    /// Rendered width of this group: chips, intra-group gaps, and label.
    /// Callers fitting hints into a constrained row measure with this
    /// instead of guessing width breakpoints.
    pub(crate) fn width(&self, ui: &egui::Ui) -> f32 {
        match self.combos {
            HintCombos::One(keys) => shortcuts::key_combo_list_width(ui, &[keys], Some(self.label)),
        }
    }

    fn show_inline(
        &self,
        ui: &mut egui::Ui,
        colors: &Colors,
    ) -> (Vec<egui::Rect>, Option<egui::Rect>) {
        match self.combos {
            HintCombos::One(keys) => {
                shortcuts::key_combo_list_inline(ui, &[keys], Some(self.label), colors)
            }
        }
    }
}

/// Explicit layout mode for [`HintBar`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HintBarMode {
    /// Centered hint rows with `SPACE_MD` top breathing room (used by `ModalShell` overlays).
    ModalFooter,
}

#[derive(Clone, Debug)]
pub(crate) struct HintBarResponse {
    pub(crate) rect: egui::Rect,
    pub(crate) chip_rects: Vec<egui::Rect>,
    pub(crate) label_rects: Vec<egui::Rect>,
}

pub(crate) struct HintBar<'a> {
    groups: &'a [HintGroup<'a>],
    mode: HintBarMode,
}

impl<'a> HintBar<'a> {
    pub(crate) fn new(groups: &'a [HintGroup<'a>]) -> Self {
        Self {
            groups,
            mode: HintBarMode::ModalFooter,
        }
    }






    pub(crate) fn show(self, ui: &mut egui::Ui, colors: &Colors) {
        let _ = self.show_measured(ui, colors);
    }

    pub(crate) fn show_measured(self, ui: &mut egui::Ui, colors: &Colors) -> HintBarResponse {
        match self.mode {
            HintBarMode::ModalFooter => self.show_modal_footer(ui, colors),
        }
    }

    fn show_modal_footer(self, ui: &mut egui::Ui, colors: &Colors) -> HintBarResponse {
        // Rows fit the part of the line that is visible, not a parent that
        // grew past its clip, so they wrap instead of running off (stint 1462).
        let full = ui
            .available_width()
            .min(ui.clip_rect().right() - ui.cursor().min.x)
            .max(0.0);

        // No divider above the hints — a hairline here splits a small modal
        // into a fake "footer zone" and makes the bottom read as dead space.
        // One MD gap separates the hints from the content above; the modal's
        // own bottom padding closes them out symmetrically.
        ui.add_space(style::SPACE_MD);

        let widths: Vec<f32> = self.groups.iter().map(|group| group.width(ui)).collect();
        let mut resp = HintBarResponse {
            rect: egui::Rect::NOTHING,
            chip_rects: Vec::new(),
            label_rects: Vec::new(),
        };
        for row in hint_rows(&widths, full, style::SPACE_MD) {
            let total = widths[row.clone()].iter().sum::<f32>()
                + style::SPACE_MD * row.len().saturating_sub(1) as f32;
            let layer = ui.layer_id();
            let start = ui
                .ctx()
                .graphics(|g| g.get(layer).map_or(0, |list| list.all_entries().len()));
            let row_resp = ui.horizontal(|ui| {
                // Every group paints straight into this one row, which has its
                // full height before the first group: a nested row per group
                // let each group grow the row and centred later groups lower
                // (stint 1461).
                ui.set_min_height(shortcuts::chip_row_height(ui));
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(((full - total) / 2.0).max(0.0));
                for (index, group) in self.groups[row].iter().enumerate() {
                    if index > 0 {
                        ui.add_space(style::SPACE_MD);
                    }
                    let (chips, label) = group.show_inline(ui, colors);
                    resp.chip_rects.extend(chips);
                    if let Some(l) = label {
                        resp.label_rects.push(l);
                    }
                }
            });
            // Keep rasterized glyph edges inside the allocated row even when
            // fractional layout coordinates round outward to the pixel grid.
            ui.ctx().graphics_mut(|g| {
                if let Some(list) = g.get_mut(layer) {
                    let end = list.all_entries().len();
                    for index in start..end {
                        list.mutate_shape(egui::layers::ShapeIdx(index), |entry| {
                            entry.clip_rect = entry.clip_rect.intersect(row_resp.response.rect);
                        });
                    }
                }
            });
            resp.rect = resp.rect.union(row_resp.response.rect);
        }
        resp
    }



}




fn hint_rows(widths: &[f32], available: f32, gap: f32) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let mut start = 0;
    let mut row_width = 0.0;

    for (index, width) in widths.iter().enumerate() {
        let next_width = if index == start {
            *width
        } else {
            row_width + gap + width
        };
        if index > start && next_width > available {
            rows.push(start..index);
            start = index;
            row_width = *width;
        } else {
            row_width = next_width;
        }
    }
    if start < widths.len() {
        rows.push(start..widths.len());
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_packing_keeps_groups_intact_and_uses_one_row_when_they_fit() {
        assert_eq!(
            hint_rows(&[72.0, 64.0, 80.0], 240.0, style::SPACE_MD),
            vec![0..3]
        );
        assert_eq!(
            hint_rows(&[72.0, 64.0, 80.0], 160.0, style::SPACE_MD),
            vec![0..2, 2..3]
        );
    }
}
