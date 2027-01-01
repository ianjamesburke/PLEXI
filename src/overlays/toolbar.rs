//! The bar across the top: where you are, and the version and help buttons.

use super::*;
use crate::ui::button;

impl PlexiApp {
    pub(crate) fn draw_toolbar(&mut self, ui: &mut egui::Ui) {
        let row = ui.max_rect();
        #[cfg(test)]
        ui.ctx()
            .data_mut(|d| d.insert_temp(egui::Id::new("titlebar_row_rect"), row));
        let update_ready = self.update_status.ready().is_some();
        let right = ui
            .with_layout(Layout::right_to_left(Align::Center), |ui| {
                let help_chord =
                    crate::ui::shortcuts::egui_chord_label(self.key_bindings.toggle_shortcuts);
                let help = button::icon_button(
                    ui,
                    "?",
                    &format!("Keyboard shortcuts ({help_chord})"),
                    &self.colors,
                );
                #[cfg(test)]
                ui.ctx().data_mut(|d| {
                    d.insert_temp(egui::Id::new(("toolbar_ctl_rect", "help")), help.rect);
                });
                if help.clicked() {
                    self.show_shortcuts = !self.show_shortcuts;
                }
                let (label, color, hint) = if update_ready {
                    (
                        format!("\u{2191} v{}", self.display_version),
                        self.colors.accent,
                        "An update is ready",
                    )
                } else {
                    (
                        format!("v{}", self.display_version),
                        self.colors.text_dim,
                        "Changelog and updates",
                    )
                };
                let version = button::toolbar_button(
                    ui,
                    button::KitButton::new(&label, &self.colors)
                        .text_size(style::TEXT_META)
                        .text_color(color),
                    hint,
                );
                #[cfg(test)]
                ui.ctx().data_mut(|d| {
                    d.insert_temp(egui::Id::new(("toolbar_ctl_rect", "version")), version.rect);
                });
                if version.clicked() {
                    self.toggle_changelog();
                }
                version.rect.left()
            })
            .inner
            - ui.spacing().item_spacing.x;

        let title = self.toolbar_title();
        let left = row.left() + style::SPACE_MD;
        let galley = crate::ui::text::elided_galley(
            ui,
            &title,
            crate::ui::theme::font_medium(style::TEXT_CAPTION),
            (right - left).max(0.0),
            crate::ui::text::Side::Leading,
        );
        // Centered in the window, moved over when it would touch a button.
        let width = galley.size().x;
        let x = (ui.ctx().content_rect().center().x - width / 2.0)
            .min(right - width)
            .max(left);
        let rect = egui::Rect::from_min_size(
            egui::pos2(x, row.center().y - galley.size().y / 2.0),
            galley.size(),
        );
        #[cfg(test)]
        ui.ctx().data_mut(|d| {
            let visible: String = galley.rows.iter().map(|row| row.text()).collect();
            d.insert_temp(egui::Id::new("titlebar_title_rect"), rect);
            d.insert_temp(egui::Id::new("titlebar_visible_title"), visible);
        });
        ui.painter()
            .galley(rect.min, galley, self.colors.text_secondary(self.colors.bg_toolbar));
        // The title stands in for a title bar, so it is the drag handle too.
        #[cfg(target_os = "macos")]
        self.window_drag_area(
            ui,
            egui::Rect::from_min_max(row.min, egui::pos2(right.max(row.left()), row.bottom())),
        );
    }

    #[cfg(target_os = "macos")]
    fn window_drag_area(&self, ui: &egui::Ui, rect: egui::Rect) {
        let response = ui.interact(
            rect,
            egui::Id::new("titlebar_drag"),
            egui::Sense::click_and_drag(),
        );
        if response.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if response.double_clicked() {
            let action = crate::platform::titlebar::double_click_action(ui.ctx());
            let maximized = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
            if let Some(command) =
                crate::platform::titlebar::double_click_command(true, action, maximized)
            {
                ui.ctx().send_viewport_cmd(command);
            }
        }
    }

    /// The context's name, and which of its windows is shown when it has more
    /// than one.
    fn toolbar_title(&self) -> String {
        let context = self.router.active();
        let windows: Vec<u64> = self
            .windows
            .iter()
            .filter(|window| window.context_id == context.context_id)
            .map(|window| window.window_id)
            .collect();
        let active = self.windows[self.active_window].window_id;
        match windows.iter().position(|id| *id == active) {
            Some(position) if windows.len() > 1 => format!(
                "{} \u{b7} Window {} / {}",
                context.name,
                position + 1,
                windows.len()
            ),
            _ => context.name.to_string(),
        }
    }
}
