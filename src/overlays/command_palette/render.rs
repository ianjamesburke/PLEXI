//! Painting the palette.

use super::*;

impl PlexiApp {
    // layout-gap: no layout-report matrix yet
    pub(crate) fn draw_command_palette(&mut self, ctx: &egui::Context) {
        let colors = self.colors;
        let Some(picker) = self
            .host
            .picker(PickerId::Palette)
            .filter(|picker| picker.is_open())
        else {
            return;
        };
        // 0.8: the palette is a launcher, not a workspace — filling nearly
        // the whole screen height read as massive.
        let max_list_h = ((ctx.content_rect().height() - 80.0 - 120.0) * 0.8).max(200.0);
        let showing_actions = picker.showing_actions();
        let enter_label = if showing_actions {
            picker.selected_action()
        } else {
            picker.selected_row().and_then(|row| row.actions.first())
        }
        .map_or("open", |action| action.label);
        let has_actions = picker
            .selected_row()
            .is_some_and(|row| row.unavailable.is_none() && !row.actions.is_empty());
        let next_stop = crate::ui::picker::next_stop_label(picker);
        let pips = |key: &RowKey| {
            self.palette_answer
                .as_ref()
                .and_then(|answer| answer.pips.get(key))
                .cloned()
        };
        // A stop with a preview widens to hold it; below the compact modal
        // width the preview half is dropped, as the notes picker does.
        let stop = picker.active_stop();
        let width = if stop.preview {
            style::MODAL_WIDTH_PALETTE_PREVIEW
                .min((ctx.content_rect().width() - style::SPACE_XL * 2.0).max(0.0))
        } else {
            style::MODAL_WIDTH_PALETTE
        };
        let show_preview = stop.preview && width >= style::MODAL_WIDTH_MD;
        let image = self
            .palette_sources
            .texture
            .as_ref()
            .filter(|(key, _)| picker.selected() == Some(key))
            .map(|(_, texture)| texture);
        let input = &mut self.palette_input;
        let mut rows = crate::ui::picker::RowsResponse::default();
        #[cfg(test)]
        let mut modal_rect = egui::Rect::NOTHING;
        // Escape is a picker key routed in order; the shell reports only the
        // scrim's click-away.
        let form = picker.form().map(|form| {
            (
                form.focused() + 1 < form.fields().len(),
                form.focused_completes(),
                form.alone(),
            )
        });
        let dismissed = ModalShell::centered("command_palette")
            .own_scroll()
            .width(width)
            .show(ctx, &colors, |ui| {
                let surface = crate::ui::focus::SurfaceKey::Overlay(
                    crate::app::input_owner::OverlaySurface::Layer(
                        crate::app::FocusKind::CommandPalette,
                    ),
                );
                if let Some((more_fields, completes, alone)) = form {
                    let id = palette_field_id();
                    crate::ui::picker::form(ui, picker, input, id, surface, &colors);
                    ui.add_space(style::SPACE_MD);
                    let enter = if more_fields { "next field" } else { "run" };
                    let mut hints = vec![HintGroup::new(&["\u{21b5}"], enter)];
                    if completes {
                        hints.push(HintGroup::new(&["tab"], "complete"));
                    }
                    if more_fields || picker.form().is_some_and(|form| form.focused() > 0) {
                        hints.push(HintGroup::alternatives(
                            &[&["\u{2318}", "j"], &["\u{2318}", "k"]],
                            "fields",
                        ));
                    }
                    hints.push(HintGroup::new(
                        &["esc"],
                        if alone { "cancel" } else { "back" },
                    ));
                    HintBar::new(&hints).show(ui, &colors);
                    return;
                }
                let stop = crate::ui::picker::field(
                    ui,
                    picker,
                    &mut input.draft,
                    palette_field_id(),
                    surface,
                    &colors,
                );
                ui.add_space(style::SPACE_SM);
                if show_preview {
                    let list_width = ((ui.available_width() - style::SPACE_MD)
                        * style::NOTES_PICKER_LIST_FRACTION)
                        .floor();
                    let preview_width = ui.available_width() - list_width - style::SPACE_MD;
                    let halves = egui::UiBuilder::new()
                        .id_salt("palette_halves")
                        .layout(egui::Layout::left_to_right(egui::Align::Min));
                    ui.scope_builder(halves, |ui| {
                        ui.spacing_mut().item_spacing.x = style::SPACE_MD;
                        let column = |salt: &str| {
                            egui::UiBuilder::new()
                                .id_salt(salt)
                                .layout(egui::Layout::top_down(egui::Align::Min))
                        };
                        ui.scope_builder(column("palette_results_half"), |ui| {
                            ui.set_width(list_width);
                            rows =
                                crate::ui::picker::results(ui, picker, max_list_h, &pips, &colors);
                        });
                        ui.scope_builder(column("palette_preview_half"), |ui| {
                            ui.set_width(preview_width);
                            crate::ui::picker::preview(
                                ui,
                                picker,
                                image,
                                max_list_h,
                                self.default_font_size,
                                &colors,
                            );
                        });
                    });
                } else {
                    rows = crate::ui::picker::results(ui, picker, max_list_h, &pips, &colors);
                }
                rows.stop = stop;
                ui.add_space(style::SPACE_SM);
                let mut hints = vec![
                    HintGroup::alternatives(&[&["\u{2318}", "j"], &["\u{2318}", "k"]], "navigate"),
                    HintGroup::new(&["\u{21b5}"], enter_label),
                ];
                if let Some(next) = next_stop.as_deref() {
                    hints.push(ScopeSwitcher::tab_hint(next));
                }
                if !showing_actions && has_actions {
                    hints.push(HintGroup::new(&["cmd", "enter"], "actions"));
                }
                hints.push(HintGroup::new(
                    &["esc"],
                    if showing_actions { "back" } else { "dismiss" },
                ));
                crate::ui::picker::footer(ui, picker, &hints, &colors);
                #[cfg(test)]
                {
                    modal_rect = ui.min_rect().expand2(egui::vec2(
                        f32::from(style::MODAL_PADDING_H),
                        f32::from(style::MODAL_PADDING_V),
                    ));
                }
            })
            .dismissed;
        // A discarded sizing pass was never seen.
        #[cfg(test)]
        if !ctx.will_discard() {
            self.palette_input.drawn = Some((rows.rects.clone(), modal_rect));
        }
        self.finish_palette_draw(ctx, rows, dismissed);
    }
}
