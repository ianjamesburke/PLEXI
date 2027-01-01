use egui::{Align2, RichText};

use crate::ui::style;
use crate::ui::theme::Colors;


pub(crate) struct ToastShell<'a> {
    id: &'a str,
    anchor: Align2,
    offset: egui::Vec2,
    max_width: f32,
}

impl<'a> ToastShell<'a> {
    pub(crate) fn bottom(id: &'a str) -> Self {
        Self {
            id,
            anchor: Align2::CENTER_BOTTOM,
            offset: egui::vec2(0.0, -40.0),
            max_width: style::TOAST_MAX_WIDTH,
        }
    }




    pub(crate) fn show<R>(
        self,
        ctx: &egui::Context,
        colors: &Colors,
        add_contents: impl FnOnce(&mut egui::Ui) -> R,
    ) -> egui::InnerResponse<R> {
        let width =
            (ctx.content_rect().width() - style::SPACE_MD * 2.0 - 32.0).clamp(0.0, self.max_width);
        let inner_width = (width - 34.0).max(0.0);
        egui::Area::new(egui::Id::new(self.id))
            .anchor(self.anchor, self.offset)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(colors.bg_sidebar)
                    .stroke(style::hairline_border(colors.border))
                    .corner_radius(style::RADIUS_SM)
                    .shadow(style::elevation_shadow())
                    .inner_margin(egui::Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.set_max_width(inner_width);
                        ui.spacing_mut().item_spacing.x = style::SPACE_MD;
                        add_contents(ui)
                    })
                    .inner
            })
    }



}



pub(crate) fn toast_caption(ui: &mut egui::Ui, text: impl Into<String>, colors: &Colors) {
    let text = text.into();
    let fitted = crate::ui::text::elide(
        ui,
        &text,
        egui::FontId::proportional(style::TEXT_CAPTION),
        ui.available_width(),
        crate::ui::text::Side::Trailing,
    );
    ui.add(
        egui::Label::new(
            RichText::new(fitted)
                .size(style::TEXT_CAPTION)
                .color(colors.text_dim),
        )
        .wrap_mode(egui::TextWrapMode::Extend),
    )
    .on_hover_text(text);
}

pub(crate) struct ProgressDots {
    active: u8,
    total: u8,
}

impl ProgressDots {
    pub(crate) fn new(active: u8, total: u8) -> Self {
        Self { active, total }
    }

    pub(crate) fn width(&self) -> f32 {
        self.total.saturating_sub(1) as f32 * 12.0 + 8.0
    }

    pub(crate) fn show(self, ui: &mut egui::Ui, colors: &Colors) -> egui::Response {
        let width = self.width();
        let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 8.0), egui::Sense::hover());

        for i in 0..self.total {
            let color = if i < self.active {
                colors.accent
            } else {
                colors.bg_active
            };
            let center = egui::pos2(rect.left() + 4.0 + i as f32 * 12.0, rect.center().y);
            ui.painter().circle_filled(center, 4.0, color);
        }

        response
    }
}





#[cfg(test)]
mod tests {




}
