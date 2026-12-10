//! The strip a plugin pane shows while one of its requests waits for the
//! person's approval (stint 2032). Host-drawn, so a plugin cannot fake or hide
//! it; the decision itself stays in Needs you.

use super::foreground::{Role, Surface};
use super::theme::Colors;
use super::{shortcuts, style, text, typography};

pub(crate) fn pane(ui: &mut egui::Ui, colors: &Colors, summary: &str) {
    let fill = colors.bg_toolbar;
    egui::Frame::new()
        .fill(fill)
        .stroke(style::hairline_border(colors.border))
        .inner_margin(egui::Margin::symmetric(
            style::SPACE_SM as i8,
            style::SPACE_XS as i8,
        ))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let surface = Surface::over(colors.bg_darkest, fill);
            let mut text_colors = *colors;
            text_colors.text_dim = surface.foreground(colors.state_needs_you, Role::SmallText);
            // One row, so a short pane keeps its view: title, key, then the
            // request elided to what is left.
            // layout-raw: src/ui/approval_wait.rs: One row keeps a short plugin pane's view: fixed title and key chips, then the request elided to the remaining width.
            ui.horizontal(|ui| {
                typography::caption_strong(ui, "Waiting on you", &text_colors);
                ui.add_space(style::SPACE_SM);
                ui.spacing_mut().item_spacing.x = 0.0;
                shortcuts::key_combo_list_inline(ui, &[&["cmd", "I"]], None, colors);
                ui.add_space(style::SPACE_SM);
                text_colors.text_dim = surface.foreground(colors.text_dim, Role::SmallText);
                let line = text::elide(
                    ui,
                    summary,
                    egui::FontId::proportional(style::TEXT_HINT),
                    ui.available_width(),
                    text::Side::Trailing,
                );
                typography::caption(ui, line, &text_colors);
            });
        });
}
