// layout-gap: no layout-report matrix yet
use crate::ui::{style, syntax::layout_job, theme::Colors};

pub(crate) struct ReadOnlyCodeViewer<'a> {
    id: egui::Id,
    code: &'a str,
    language: &'a str,
    line_numbers: bool,
    max_height: Option<f32>,
}

impl<'a> ReadOnlyCodeViewer<'a> {
    pub(crate) fn new(id: egui::Id, code: &'a str, language: &'a str) -> Self {
        Self {
            id,
            code,
            language,
            line_numbers: false,
            max_height: None,
        }
    }

    pub(crate) fn line_numbers(mut self, line_numbers: bool) -> Self {
        self.line_numbers = line_numbers;
        self
    }

    pub(crate) fn max_height(mut self, max_height: f32) -> Self {
        self.max_height = Some(max_height);
        self
    }

    pub(crate) fn show(self, ui: &mut egui::Ui, colors: &Colors) -> egui::Response {
        let id = self.id;
        let max_height = self.max_height.unwrap_or(220.0);
        let spans = crate::editor::highlight::highlight_text(self.code, self.language);
        let job = layout_job(
            self.code,
            &spans,
            &egui::TextStyle::Monospace.resolve(ui.style()),
            colors,
            colors.bg_active,
            self.line_numbers,
        );

        egui::Frame::new()
            .fill(colors.bg_active)
            .stroke(egui::Stroke::new(1.0_f32, colors.border))
            .corner_radius(style::RADIUS_MD)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                egui::ScrollArea::both()
                    .id_salt(id)
                    .max_height(max_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| ui.add(egui::Label::new(job).selectable(true)))
                    .inner
            })
            .response
    }
}
