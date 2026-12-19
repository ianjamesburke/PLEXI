use super::*;
use crate::app::zoom::ZoomLevel;
use crate::ui::button;
use crate::ui::foreground::{Role, Surface};

impl PlexiApp {
    pub(crate) fn draw_toolbar(&mut self, ui: &mut egui::Ui) {
        static FIRST_PAINT: std::sync::Once = std::sync::Once::new();
        FIRST_PAINT
            .call_once(|| log::info!("toolbar: painting unified context and window navigation"));
        let capture = crate::ui::layout_report::Capture::begin(ui.painter(), "titlebar");
        let row = ui.max_rect();
        ui.ctx()
            .data_mut(|d| d.insert_temp(egui::Id::new("titlebar_row_rect"), row));
        // Once, after input: the navigation row and sidebar paint from this rebuild.
        self.sync_attention_queue();
        let (mail_icon, mail_count, _) = crate::app::attention_queue::format_attention_mailbox(
            self.attention_queue.ask_count(),
            self.attention_queue.failed_count(),
            self.attention_queue.total_count(),
        );
        let measure = |label: &str, size: f32| {
            button::KitButton::new(label, &self.colors)
                .kind(button::ButtonKind::Ghost)
                .compact()
                .text_size(size)
                .min_width_at_least(style::BUTTON_H_MD - style::SPACE_SM)
                .natural_width(ui)
        };
        let version_text = format!(
            "{}v{}",
            if self.update_status.ready().is_some() {
                "↑ "
            } else {
                ""
            },
            self.display_version
        );
        let full_width = measure(&format!("{mail_icon} {mail_count}"), style::TEXT_CONTROL)
            + measure(&version_text, style::TEXT_META)
            + measure("?", style::TEXT_CONTROL)
            + if host_ui_gallery_available() {
                measure("UI", style::TEXT_CONTROL) + ui.spacing().item_spacing.x
            } else {
                0.0
            }
            + ui.spacing().item_spacing.x * 2.0;
        let (breadcrumb, position) = self.toolbar_navigation();
        let font = crate::ui::theme::font_medium(style::TEXT_CAPTION);
        let measure_text = |ui: &egui::Ui, text: &str| {
            ui.fonts_mut(|fonts| {
                // layout-raw: src/overlays/toolbar.rs::draw_toolbar: Measure navigation in its painted font before choosing which controls fit.
                fonts.layout_no_wrap(text.to_owned(), font.clone(), egui::Color32::PLACEHOLDER)
            })
            .size()
            .x
        };
        // Reserve space for the current context and its window before showing
        // secondary controls. A long ancestry alone cannot force overflow on a wide window.
        let path_reserve = measure_text(ui, &breadcrumb)
            .clamp(style::PANE_HEADER_TITLE_MIN, 2.0 * style::PANE_HEADER_TITLE_MIN);
        let position_width = measure_text(ui, &position);
        let navigation_width = style::SPACE_MD + path_reserve + position_width + style::SPACE_SM;
        let compact = row.width() < full_width + ui.spacing().item_spacing.x + navigation_width;
        if compact {
            ui.ctx().data_mut(|d| {
                for name in ["gallery", "help", "version"] {
                    d.remove::<egui::Rect>(egui::Id::new(("toolbar_ctl_rect", name)));
                }
            });
        } else {
            ui.ctx().data_mut(|d| {
                d.remove::<egui::Rect>(egui::Id::new(("toolbar_ctl_rect", "overflow")))
            });
        }
        let changelog_label = if self.update_status.ready().is_some() {
            "Update available · Changelog"
        } else {
            "Changelog"
        };
        let mailbox_rect = ui.horizontal(|ui| {
            // Right side — help button + notification badge
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if compact {
                    let mut toggle_changelog = false;
                    let (overflow, _) = button::overflow_menu(ui, "…", &self.colors, |ui| {
                        if button::menu_item(ui, "Keyboard shortcuts", &self.colors).clicked() {
                            self.show_shortcuts = !self.show_shortcuts;
                            ui.close();
                        }
                        if button::menu_item(ui, changelog_label, &self.colors).clicked() {
                            toggle_changelog = true;
                            ui.close();
                        }
                        if host_ui_gallery_available()
                            && button::menu_item(ui, "Host UI gallery", &self.colors).clicked()
                        {
                            self.show_ui_gallery = !self.show_ui_gallery;
                            ui.close();
                        }
                    });
                    if toggle_changelog {
                        self.toggle_changelog();
                    }
                    overflow.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Toolbar actions"));
                    record_toolbar_rect(ui, "overflow", overflow.rect);
                }
                if !compact && host_ui_gallery_available() {
                    let gallery = button::toolbar_button(
                        ui,
                        button::KitButton::new("UI", &self.colors).text_color(self.colors.text_dim),
                        "Host UI gallery",
                    );
                    record_toolbar_rect(ui, "gallery", gallery.rect);
                    if gallery.clicked() {
                        self.show_ui_gallery = !self.show_ui_gallery;
                        log::info!(
                            "ui_gallery: {} from debug toolbar",
                            if self.show_ui_gallery {
                                "opened"
                            } else {
                                "closed"
                            }
                        );
                    }
                }

                if !compact {
                let help = button::icon_button(ui, "?", "Keyboard shortcuts (\u{2318}/)", &self.colors);
                record_toolbar_rect(ui, "help", help.rect);
                if help.clicked() {
                    self.show_shortcuts = !self.show_shortcuts;
                }

                let (version_label, version_color) = if self.update_status.ready().is_some() {
                    (format!("\u{2191} v{}", self.display_version), self.colors.accent)
                } else {
                    (format!("v{}", self.display_version), self.colors.text_dim)
                };
                let hover_text = if self.update_status.ready().is_some() {
                    "Update available — click to open changelog"
                } else {
                    "Changelog"
                };
                let version = button::toolbar_button(
                    ui,
                    button::KitButton::new(&version_label, &self.colors).text_size(style::TEXT_META).text_color(version_color),
                    hover_text,
                );
                record_toolbar_rect(ui, "version", version.rect);
                if version.clicked() {
                    self.toggle_changelog();
                }
                }

                let asks = self.attention_queue.ask_count();
                let failed = self.attention_queue.failed_count();
                let total = self.attention_queue.total_count();

                let (icon, count_str, state) =
                    crate::app::attention_queue::format_attention_mailbox(asks, failed, total);
                let color = match state {
                    crate::app::attention_queue::AttentionMailboxVisualState::Empty => {
                        self.colors.text_dim
                    }
                    crate::app::attention_queue::AttentionMailboxVisualState::AsksPresent => {
                        self.colors.zoom_needs
                    }
                    crate::app::attention_queue::AttentionMailboxVisualState::Failed => {
                        self.colors.zoom_failed
                    }
                    crate::app::attention_queue::AttentionMailboxVisualState::ResultOrNotice => {
                        self.colors.zoom_notice
                    }
                };

                let label = format!("{icon} {count_str}");
                let hover_text = if total == 0 {
                    "Attention Queue (\u{2318}I) \u{2014} Queue is calm"
                } else {
                    "Attention Queue (\u{2318}I)"
                };

                let mailbox = button::toolbar_button(
                    ui,
                    button::KitButton::new(&label, &self.colors).text_color(color),
                    hover_text,
                );
                record_toolbar_rect(ui, "attention_mailbox", mailbox.rect);
                record_toolbar_rect(ui, "attention_chip", mailbox.rect);
                ui.ctx().data_mut(|d| {
                    d.insert_temp(egui::Id::new("attention_chip_rect"), mailbox.rect);
                    d.insert_temp(egui::Id::new("attention_mailbox_rect"), mailbox.rect);
                    d.insert_temp(egui::Id::new("attention_mailbox_color"), color);
                });
                if mailbox.clicked() {
                    log::info!(
                        "attention_mailbox: activated via pointer click (asks={}, failed={}, total={})",
                        asks,
                        failed,
                        total
                    );
                    self.toggle_attention_queue_list();
                }
                mailbox.rect
            }).inner
        }).inner;

        let capture = {
            let mut capture = capture;
            let right = mailbox_rect.left() - ui.spacing().item_spacing.x;
            let mut navigation_row = row;
            // Keep a strip of background next to the native controls for window drag.
            navigation_row.min.x = (row.left() + style::SPACE_MD).min(row.right());
            let available = (right - navigation_row.left()).max(0.0);
            let title = format!("{breadcrumb}{position}");
            let accessible_title = format!("Context: {title}");
            let position = if available - position_width < path_reserve {
                position.replace(" · Window ", " · ")
            } else {
                position
            };
            let path_width = available - measure_text(ui, &position) - style::SPACE_SM;
            let path = crate::ui::text::elide(
                ui,
                &breadcrumb,
                font.clone(),
                path_width,
                crate::ui::text::Side::Leading,
            );
            let visible = if !path.is_empty() || (!position.is_empty() && path_width >= 0.0) {
                format!("{path}{position}")
                    .trim_start_matches(" · ")
                    .to_owned()
            } else {
                String::new()
            };
            let galley = ui.fonts_mut(|fonts| {
                fonts.layout_no_wrap(visible.clone(), font, egui::Color32::PLACEHOLDER)
            });
            let rect = titlebar_title_rect(
                navigation_row,
                ui.ctx().content_rect().center().x,
                right,
                galley.size(),
            );
            capture.text_slot(
                "title",
                &galley,
                egui::Rect::from_min_max(row.min, egui::pos2(right.max(row.left()), row.bottom())),
            );
            if let Some(rect) = rect {
                let text_color = Surface::over(self.colors.bg_darkest, self.colors.bg_toolbar)
                    .foreground(self.colors.text_primary, Role::SmallText);
                ui.painter()
                    // layout-raw: src/overlays/toolbar.rs::draw_toolbar: Paint in the measured navigation slot.
                    .galley(rect.min, galley, text_color);
                let sense = if ui.memory(|memory| memory.options.screen_reader) {
                    egui::Sense::focusable_noninteractive()
                } else {
                    egui::Sense::hover()
                };
                // layout-raw: src/overlays/toolbar.rs::draw_toolbar: The accessible breadcrumb and tooltip use the measured text bounds.
                let response = ui.interact(rect, ui.id().with("context_navigation"), sense);
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &accessible_title)
                });
                if visible != title {
                    response.on_hover_text(&title);
                }
            }
            #[cfg(target_os = "macos")]
            let title = rect.unwrap_or(egui::Rect::NOTHING);
            #[cfg(target_os = "macos")]
            let end = right.clamp(row.left(), row.right());
            #[cfg(target_os = "macos")]
            let spans = if title.is_positive() {
                [(row.left(), title.left()), (title.right(), end)]
            } else {
                [(row.left(), end), (end, end)]
            };
            #[cfg(target_os = "macos")]
            for (index, (left, right)) in spans.into_iter().enumerate() {
                if right <= left {
                    continue;
                }
                let drag_rect = egui::Rect::from_min_max(
                    egui::pos2(left, row.top()),
                    egui::pos2(right, row.bottom()),
                );
                // layout-raw: src/overlays/toolbar.rs::draw_toolbar: Window drag regions use measured toolbar and title bounds; titlebar fixtures and pointer tests cover their exclusions.
                let response = ui.interact(
                    drag_rect,
                    egui::Id::new(("titlebar_drag", index)),
                    egui::Sense::click_and_drag(),
                );
                if response.drag_started() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if response.double_clicked() {
                    let action = crate::platform::titlebar::double_click_action(ui.ctx());
                    log::info!("titlebar: double click action {action:?}");
                    let maximized = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                    if let Some(command) =
                        crate::platform::titlebar::double_click_command(true, action, maximized)
                    {
                        ui.ctx().send_viewport_cmd(command);
                    }
                }
            }
            ui.ctx().data_mut(|d| {
                d.insert_temp(
                    egui::Id::new("titlebar_title_rect"),
                    rect.unwrap_or(egui::Rect::NOTHING),
                );
                d.insert_temp(egui::Id::new("titlebar_visible_title"), visible);
            });
            capture
        };
        let safe = crate::platform::titlebar::logical_safe_area(ui.ctx());
        let excluded = egui::Rect::from_min_size(ui.ctx().content_rect().min, safe);
        capture.finish(
            ui.painter(),
            row,
            self.colors.bg_toolbar,
            vec![],
            vec![excluded],
        );
        if let Some((hint, at)) = &self.attention_queue.transient_hint {
            let remaining = std::time::Duration::from_millis(1600).saturating_sub(at.elapsed());
            if !remaining.is_zero() {
                let ctx = ui.ctx();
                let offset = crate::platform::titlebar::toolbar_height(ctx) + style::SPACE_SM;
                crate::ui::toast::ToastShell::top("toolbar_feedback")
                    .offset(egui::vec2(0.0, offset))
                    .max_width(style::TOAST_BAR_MAX_WIDTH)
                    .show(ctx, &self.colors, |ui| {
                        crate::ui::typography::body(ui, hint, &self.colors);
                    });
                ctx.request_repaint_after(
                    remaining + std::time::Duration::from_secs_f32(ctx.input(|i| i.predicted_dt)),
                );
            }
        }
    }

    fn toolbar_navigation(&self) -> (String, String) {
        let active = self.router.active().context_id;
        match self.zoom.level {
            ZoomLevel::TreeAtlas => (
                self.context_breadcrumb_string(self.zoom.atlas_focused_context.unwrap_or(active)),
                " · Tree Atlas".to_owned(),
            ),
            ZoomLevel::Columns => {
                let windows = self
                    .windows
                    .iter()
                    .enumerate()
                    .filter(|(_, window)| window.context_id == active);
                let count = windows.clone().count();
                let position = windows
                    .filter(|(index, _)| *index < self.active_window)
                    .count()
                    + 1;
                let position = if count > 1 {
                    format!(" · Window {position} / {count}")
                } else {
                    String::new()
                };
                (self.context_breadcrumb_string(active), position)
            }
        }
    }
}

fn titlebar_title_rect(
    row: egui::Rect,
    center_x: f32,
    right: f32,
    size: egui::Vec2,
) -> Option<egui::Rect> {
    let controls_width = (row.right() - right).max(0.0);
    let slots = [crate::ui::bounded::Slot {
        id: "controls",
        width: controls_width,
        compact: None,
        required: true,
    }];
    let layout = crate::ui::bounded::allocate(row, 0.0, 0.0, &slots).ok()?;
    crate::ui::bounded::centered_text(layout.text, center_x, size)
}

#[cfg(all(test, target_os = "macos"))]
mod titlebar_tests {
    use super::*;

    #[test]
    fn titlebar_centers_then_shifts_and_hides() {
        let row = egui::Rect::from_min_max(egui::pos2(80.0, 0.0), egui::pos2(800.0, 28.0));
        let size = egui::vec2(200.0, 12.0);
        let centered = titlebar_title_rect(row, 400.0, 700.0, size).unwrap();
        assert_eq!(centered.center().x, 400.0);
        let shifted = titlebar_title_rect(row, 400.0, 450.0, size).unwrap();
        assert_eq!(shifted.right(), 450.0);
        assert!(titlebar_title_rect(row, 400.0, 200.0, size).is_none());
        assert!(titlebar_title_rect(row, 400.0, 700.0, egui::Vec2::ZERO).is_none());
    }
}

/// Publish a toolbar control's rect so layout tests can check chrome for overlap.
fn record_toolbar_rect(ui: &egui::Ui, name: &'static str, rect: egui::Rect) {
    ui.ctx()
        .data_mut(|d| d.insert_temp(egui::Id::new(("toolbar_ctl_rect", name)), rect));
}

fn host_ui_gallery_available() -> bool {
    cfg!(debug_assertions)
        || crate::config::build_channel()
            .as_deref()
            .is_some_and(|channel| channel.starts_with("pr-"))
}
