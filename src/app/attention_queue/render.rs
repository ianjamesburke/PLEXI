//! Painting the list panel and the Decision Overlay.

use super::*;

impl PlexiApp {
    /// Draw the pulled-up Attention Queue list (`Cmd+I`) and/or the Decision Overlay.
    // layout-gap: no layout-report matrix yet
    pub(crate) fn draw_attention_queue_and_decision_overlay(&mut self, ctx: &egui::Context) {
        self.sync_attention_queue();
        // Only the top surface draws and takes hits: a queue covered by the
        // palette or an approval waits beneath it (stint 1391).
        if self.focus_stack.top() != Some(crate::app::FocusKind::AttentionQueue) {
            return;
        }
        if !ctx.will_discard() {
            self.focus_stack.note_drawn(
                crate::app::FocusKind::AttentionQueue,
                ctx.cumulative_pass_nr(),
            );
        }
        if self.attention_queue.open {
            self.draw_attention_queue_list_panel(ctx);
        }
        if self.attention_queue.decision_overlay.is_some() {
            self.draw_decision_overlay_modal(ctx);
        }
    }

    // layout-gap: no layout-report matrix yet
    fn draw_attention_queue_list_panel(&mut self, ctx: &egui::Context) {
        if self.attention_queue.selected_bar_id.is_none() {
            self.attention_queue.selected_bar_id =
                self.attention_queue.items.first().map(|bar| bar.id.clone());
        }
        let colors = self.colors;
        let screen = ctx.content_rect();

        let mut scrim_clicked = false;

        // Scrim behind the pulled-up queue list, positioned below the toolbar
        // so the top chrome and mailbox button remain interactively accessible.
        let scrim_rect = Rect::from_min_max(
            Pos2::new(
                screen.min.x,
                screen.min.y + crate::platform::titlebar::toolbar_height(ctx),
            ),
            screen.max,
        );
        egui::Area::new(egui::Id::new("attention_queue_scrim"))
            .order(Order::Foreground)
            .fixed_pos(scrim_rect.min)
            .fade_in(false)
            .show(ctx, |ui| {
                ui.painter()
                    .rect_filled(scrim_rect, CornerRadius::ZERO, colors.scrim_queue);
                if ui.allocate_rect(scrim_rect, egui::Sense::click()).clicked() {
                    scrim_clicked = true;
                }
            });

        let panel_w = style::QUEUE_PANEL_W.min(screen.width() - 32.0).max(280.0);
        let pos = Pos2::new(
            screen.max.x - panel_w - style::SPACE_MD,
            screen.min.y
                + crate::platform::titlebar::toolbar_height(ctx)
                + style::SPACE_SM,
        );

        let mut clicked_id = None;
        let mut dismiss_id: Option<String> = None;

        egui::Area::new(egui::Id::new("attention_queue_panel"))
            .order(Order::Tooltip)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(colors.terminal_bg)
                    .stroke(Stroke::new(1.5_f32, colors.border))
                    .corner_radius(style::RADIUS_MOTORWAYS)
                    .shadow(style::motorways_shadow(colors.shadow_flat))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 24.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Attention Queue")
                                    .font(crate::ui::theme::font_medium(style::TEXT_BODY))
                                    .color(colors.text_primary),
                            );
                            let asks = self.attention_queue.ask_count();
                            let total = self.attention_queue.total_count();
                            ui.label(
                                RichText::new(format_attention_queue_header_count(asks, total))
                                    .size(style::TEXT_CAPTION)
                                    .color(if asks > 0 {
                                        colors.zoom_needs
                                    } else {
                                        colors.text_dim
                                    }),
                            );
                            HintBar::new(&[
                                HintGroup::alternatives(&[&["j"], &["k"]], "move"),
                                HintGroup::new(&["Enter"], "open"),
                                HintGroup::new(&["x"], "dismiss"),
                                HintGroup::new(&["Esc"], "close"),
                            ])
                            .inline_status_bar()
                            .show(ui, &colors);
                        });
                        ui.add_space(style::SPACE_SM);

                        if let Some((hint, at)) = &self.attention_queue.list_hint {
                            let remaining =
                                Duration::from_millis(1600).saturating_sub(at.elapsed());
                            if !remaining.is_zero() {
                                ui.label(
                                    RichText::new(hint)
                                        .size(style::TEXT_HINT)
                                        .color(colors.zoom_needs),
                                );
                                ui.add_space(style::SPACE_XS);
                                ctx.request_repaint_after(remaining);
                            }
                        }

                        if self.attention_queue.items.is_empty() {
                            ui.label(
                                RichText::new("Queue is calm — no pending asks or results.")
                                    .size(style::TEXT_CAPTION)
                                    .color(colors.text_dim),
                            );
                            return;
                        }

                        let scroll_to_selected =
                            std::mem::take(&mut self.attention_queue.scroll_to_selected);
                        // Everything below the rows: frame margin, then a gap to the edge.
                        let max_h =
                            (screen.max.y - ui.cursor().top() - 12.0 - style::SPACE_MD).max(0.0);
                        let row_width = crate::ui::list::scroll_content_width(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("attention_queue_scroll")
                            .max_height(max_h)
                            .min_scrolled_height(max_h)
                            .auto_shrink([false, true])
                            .animated(false)
                            .show(ui, |ui| {
                                ui.set_width(row_width);
                                for bar in &self.attention_queue.items {
                                    let is_selected = self.attention_queue.selected_bar_id.as_ref()
                                        == Some(&bar.id);
                                    let state = match bar.category {
                                        QueueCategory::Ask => CardState::NeedsYou,
                                        QueueCategory::Failed => CardState::Failed,
                                        QueueCategory::Result | QueueCategory::Done => {
                                            CardState::Done
                                        }
                                        QueueCategory::Notice => CardState::Idle,
                                    };
                                    let is_ask = bar.category == QueueCategory::Ask;
                                    let subtitle = if bar.locked {
                                        format!("LOCKED · {}", bar.context_path)
                                    } else {
                                        bar.context_path.clone()
                                    };
                                    let spec = CardSpec {
                                        state,
                                        title: &bar.pane_name,
                                        subtitle: &subtitle,
                                        detail: &bar.summary,
                                        badge: Some(if is_ask {
                                            (
                                                format!(
                                                    "{} ▸ {}{}",
                                                    crate::ui::shortcuts::key_text(&["Enter"]),
                                                    if matches!(bar.source, QueueSource::RawWasmReview { .. } | QueueSource::CapabilityReview { .. }) {
                                                        "Review"
                                                    } else if bar.options.is_empty() {
                                                        if self
                                                            .find_pane_in_any_window(bar.pane_id)
                                                            .is_some()
                                                        {
                                                            "Open pane"
                                                        } else {
                                                            "Pane unavailable"
                                                        }
                                                    } else {
                                                        "Decide"
                                                    },
                                                    if matches!(
                                                        bar.source,
                                                        QueueSource::NeedsYou {
                                                            dismissible: true,
                                                            ..
                                                        }
                                                    ) {
                                                        format!(
                                                            " · {} ▸ Dismiss",
                                                            crate::ui::shortcuts::key_text(&["x"])
                                                        )
                                                    } else {
                                                        String::new()
                                                    }
                                                ),
                                                colors.zoom_needs,
                                            )
                                        } else {
                                            ("✕".to_string(), colors.text_dim)
                                        }),
                                    };
                                    let row_w = ui.available_width();
                                    let layout = layout_card(ctx, CardForm::Bar, &spec, row_w);
                                    let (_, row_rect) =
                                        ui.allocate_space(Vec2::new(row_w, layout.height));
                                    if is_selected && scroll_to_selected {
                                        ui.scroll_to_rect(row_rect, None);
                                    }
                                    let clicked = |rect, action| {
                                        let hit = ui.interact(
                                            rect,
                                            egui::Id::new((action, &bar.id)),
                                            Sense::click(),
                                        );
                                        hit.clicked()
                                    };
                                    if clicked(row_rect, "queue_bar_activate") {
                                        clicked_id = Some(bar.id.clone());
                                    }
                                    let badge_rect = paint_card(
                                        &ui.painter_at(row_rect),
                                        row_rect,
                                        &layout,
                                        &spec,
                                        &colors,
                                        colors.tile_bg,
                                        is_selected,
                                    );
                                    if !is_ask
                                        && clicked(
                                            badge_rect.expand2(Vec2::new(4.0, 6.0)),
                                            "queue_bar_dismiss",
                                        )
                                    {
                                        dismiss_id = Some(bar.id.clone());
                                    }
                                    ui.add_space(style::SPACE_XS);
                                }
                            });
                    });
            });

        if scrim_clicked {
            self.toggle_attention_queue_list();
            return;
        }

        if let Some(id) = dismiss_id {
            self.dismiss_queue_bar(&id);
        } else if let Some(id) = clicked_id {
            if let Some(bar) = self.resolve_queue_bar(&id) {
                self.attention_queue.selected_bar_id = Some(id);
                self.activate_attention_bar(&bar);
            }
        }
    }

    // layout-gap: no layout-report matrix yet
    fn draw_decision_overlay_modal(&mut self, ctx: &egui::Context) {
        let Some(overlay) = self.attention_queue.decision_overlay.clone() else {
            return;
        };
        let colors = self.colors;
        let screen = ctx.Viewport_rect_fallback();

        // Dark see-through layer over the dimmed pane (`rgba(12, 14, 20, 0.80)`).
        egui::Area::new(egui::Id::new("decision_overlay_scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (_, painter) = ui.allocate_painter(screen.size(), Sense::click());
                painter.rect_filled(screen, CornerRadius::ZERO, colors.scrim_decision);
            });

        let modal_w = style::DECISION_MODAL_W
            .min(screen.width() - 32.0)
            .max(300.0);
        let mut picked_option: Option<usize> = None;
        let mut go_back = false;
        let mut other = overlay
            .grouped
            .as_ref()
            .and_then(|group| group.current().1.other.clone());

        let v_margin = 18_i8;
        let max_h = (screen.height() - 2.0 * (style::SPACE_MD + f32::from(v_margin))).max(160.0);

        egui::Area::new(egui::Id::new("decision_overlay_card"))
            .order(Order::Tooltip)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fade_in(false)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(colors.terminal_bg)
                    .stroke(Stroke::new(2.0_f32, colors.zoom_needs))
                    .corner_radius(style::RADIUS_MOTORWAYS)
                    .shadow(style::motorways_shadow(colors.shadow_flat))
                    .inner_margin(egui::Margin::symmetric(20, v_margin))
                    .show(ui, |ui| {
                        ui.set_width(modal_w);
                        let scroll_out = egui::ScrollArea::vertical()
                            .id_salt("decision_overlay_scroll")
                            .max_height(max_h)
                            .min_scrolled_height(max_h)
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                            )
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.set_width(modal_w);

                                if let Some((err_id, err_msg)) = &self.attention_queue.decision_error
                                {
                                    if err_id == &overlay.ask_id {
                                        let (line, color) = if err_msg.is_wait() {
                                            (err_msg.to_string(), colors.text_primary)
                                        } else {
                                            (format!("Decision failed: {err_msg}"), colors.danger)
                                        };
                                        ui.label(
                                            RichText::new(line).color(color).size(style::TEXT_HINT),
                                        );
                                    }
                                }

                                // Header: ◆ Needs you · pane_name · context_path
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("◆ NEEDS YOU")
                                            .font(crate::ui::theme::font_medium(
                                                style::TEXT_CAPTION,
                                            ))
                                            .color(colors.zoom_needs),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "· {} ({})",
                                            overlay.pane_name, overlay.context_path
                                        ))
                                        .size(style::TEXT_CAPTION)
                                        .color(colors.text_dim),
                                    );
                                });
                                ui.add_space(style::SPACE_SM);

                                // Question: wrapped in full, the overlay grows to fit.
                                let question_font =
                                    crate::ui::theme::font_medium(style::TEXT_TITLE);
                                wrapped_label(
                                    ui,
                                    &overlay.question,
                                    question_font,
                                    colors.text_primary,
                                    modal_w,
                                );
                                ui.add_space(style::SPACE_SM);

                                if let Some(group) = &overlay.grouped {
                                    let (question, _) = group.current();
                                    ui.label(crate::host::guest_text::shown(&question.header));
                                    if question.multi_select {
                                        ui.label("Select all that apply.");
                                    }
                                    if group.current > 0
                                        && ui.add(
                                            KitButton::new("Previous question", &colors)
                                                .kind(ButtonKind::Ghost)
                                                .size(ButtonSize::Sm)
                                                .focusable(false),
                                        ).clicked()
                                    {
                                        go_back = true;
                                    }
                                } else {
                                    // Command text in monospace block
                                    egui::Frame::NONE
                                        .fill(colors.code_bg)
                                        .stroke(Stroke::new(1.0_f32, colors.border))
                                        .corner_radius(style::RADIUS_BAR)
                                        .inner_margin(egui::Margin::symmetric(12, 10))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            let code_w = ui.available_width();
                                            wrapped_label(
                                                ui,
                                                &overlay.command_text,
                                                FontId::new(
                                                    style::TEXT_CAPTION,
                                                    FontFamily::Monospace,
                                                ),
                                                colors.text_primary,
                                                code_w,
                                            );
                                        });
                                }
                                ui.add_space(style::SPACE_MD);

                                // Options and grouped-question controls. Until the
                                // arm delay passes, rows are dimmed and take no click.
                                let now = self.attention_queue.decision_time();
                                let armed = self.attention_queue.decision_guard.input(now, false).armed;
                                if !armed {
                                    ctx.request_repaint_after(
                                        self.attention_queue.decision_guard.remaining(now)
                                            + Duration::from_millis(50),
                                    );
                                }
                                for (idx, opt) in overlay.options.iter().enumerate() {
                                    let is_sel = idx == overlay.selected_idx;
                                    let fill = if is_sel {
                                        colors.focus_fill
                                    } else {
                                        colors.tile_bg
                                    };
                                    let stroke = if is_sel {
                                        Stroke::new(1.5_f32, colors.accent)
                                    } else {
                                        // Same width as the selected stroke so selection never resizes the row.
                                        Stroke::new(1.5_f32, colors.border)
                                    };
                                    let resp = egui::Frame::NONE
                                        .fill(fill)
                                        .stroke(stroke)
                                        .corner_radius(style::RADIUS_BAR)
                                        .inner_margin(egui::Margin::symmetric(12, 9))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            if !armed {
                                                ui.set_opacity(0.45);
                                            }
                                            if let Some(group) = &overlay.grouped {
                                                let (question, draft) = group.current();
                                                if let Some(choice) = question.options.get(idx) {
                                                    let mut display = opt.clone();
                                                    if draft.selected.contains(&idx) {
                                                        display.label = format!("✓ {}", opt.label);
                                                    }
                                                    paint_option_row(
                                                        ui,
                                                        idx + 1,
                                                        &display,
                                                        &colors,
                                                    );
                                                    let description =
                                                        crate::host::guest_text::shown(
                                                            &choice.description,
                                                        );
                                                    if !description.is_empty() {
                                                        ui.label(
                                                            RichText::new(description)
                                                                .color(colors.text_dim),
                                                        );
                                                    }
                                                } else {
                                                    paint_option_row(ui, idx + 1, opt, &colors);
                                                }
                                            } else {
                                                paint_option_row(ui, idx + 1, opt, &colors);
                                            }
                                        })
                                        .response
                                        .interact(Sense::click());

                                    if is_sel && matches!(overlay.source, QueueSource::EventConsent { .. }) {
                                        // Tab, J/K and the arrows share one selection.
                                        // Only the selected row participates in egui focus.
                                        let surface = crate::ui::focus::SurfaceKey::Overlay(
                                            crate::app::input_owner::OverlaySurface::DecisionOverlay,
                                        );
                                        crate::ui::focus::register_focus_trap(ctx, surface, &[resp.id]);
                                        crate::ui::focus::claim_text_surface(ctx, surface, resp.id);
                                    }

                                    // These rows paint their own text, so every decision needs
                                    // an explicit accessible button label.
                                    resp.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::WidgetType::Button,
                                            true,
                                            &opt.label,
                                        )
                                    });
                                    let rect = resp.rect;
                                    self.approval_buttons.push(crate::app::ApprovalButton {
                                        label: opt.label.clone(),
                                        bounds: [rect.min.x, rect.min.y, rect.max.x, rect.max.y],
                                        pending_request_id: overlay.ask_id.clone(),
                                    });
                                    if armed && resp.clicked_by(egui::PointerButton::Primary) {
                                        picked_option = Some(idx);
                                    }
                                    if opt.key == "other" {
                                        if let Some(value) = &mut other {
                                            crate::ui::text_field::TextField::singleline(
                                                egui::Id::new(OTHER_ANSWER_FIELD),
                                                "Your answer",
                                            )
                                            .surface(crate::ui::focus::SurfaceKey::Overlay(
                                                crate::app::input_owner::OverlaySurface::DecisionOverlay,
                                            ))
                                            .show(ui, value, &colors);
                                        }
                                    }
                                    ui.add_space(style::SPACE_XS);
                                }

                                ui.add_space(style::SPACE_SM);
                                if let Some((ref hint_text, at)) = overlay.hint {
                                    if at.elapsed() < Duration::from_secs(3) {
                                        ui.label(
                                            RichText::new(hint_text)
                                                .size(style::TEXT_HINT)
                                                .color(colors.zoom_needs),
                                        );
                                    }
                                }
                                HintBar::new(&[
                                    HintGroup::new(&["1\u{2013}9"], "pick"),
                                    HintGroup::alternatives(&[&["j"], &["k"]], "move"),
                                    HintGroup::new(&["Enter"], "confirm"),
                                    HintGroup::new(&["Esc"], "close"),
                                ])
                                .show(ui, &colors);
                            });
                        if scroll_out.content_size.y <= scroll_out.inner_rect.height() + 0.5 {
                            ui.ctx().data_mut(|d| {
                                d.remove::<egui::scroll_area::State>(scroll_out.id);
                            });
                        }
                        let card_inner_size = ui.min_rect().size();
                        ui.ctx().data_mut(|d| {
                            d.insert_temp(
                                egui::Id::new("decision_overlay_scroll_metrics"),
                                (
                                    scroll_out.content_size,
                                    scroll_out.inner_rect.size(),
                                    card_inner_size,
                                    scroll_out.id,
                                ),
                            );
                        });
                    });
            });

        if let Some(current) = self.attention_queue.decision_overlay.as_mut() {
            if let Some(group) = &mut current.grouped {
                group.drafts[group.current].other = other;
                if go_back && !self.synthetic_input_frame {
                    group.current -= 1;
                    current.hint = None;
                    current.show_grouped_question();
                }
            }
        }
        if let Some(idx) = picked_option {
            self.request_decision_overlay_option(idx);
        }
    }
}

/// One decision-overlay option row body: index, label, and (when recommended)
/// an inline right-aligned tag. Every row is exactly one body-text line tall;
/// the label ellipsizes to the width the tag leaves, so the tag never grows
/// the row.
fn paint_option_row(
    ui: &mut egui::Ui,
    number: usize,
    opt: &QueueOption,
    colors: &crate::ui::theme::Colors,
) {
    let body_font = crate::ui::theme::font_medium(style::TEXT_BODY);
    let num_font = FontId::new(style::TEXT_CAPTION, FontFamily::Monospace);
    let tag_font = FontId::proportional(style::TEXT_HINT);
    let row_h = ui.fonts_mut(|f| f.row_height(&body_font));
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::hover());
    let painter = ui.painter_at(rect);

    let num = ui.fonts_mut(|f| f.layout_no_wrap(number.to_string(), num_font, colors.accent));
    painter.galley(
        egui::pos2(rect.min.x, rect.center().y - num.size().y / 2.0),
        num.clone(),
        colors.accent,
    );
    let mut right = rect.max.x;
    if opt.recommended {
        let tag = ui.fonts_mut(|f| {
            f.layout_no_wrap("★ Recommended".to_string(), tag_font, colors.zoom_needs)
        });
        right -= tag.size().x;
        painter.galley(
            egui::pos2(right, rect.center().y - tag.size().y / 2.0),
            tag,
            colors.zoom_needs,
        );
        right -= style::SPACE_SM;
    }
    let label_left = rect.min.x + num.size().x + style::SPACE_XS;
    let label = crate::ui::text::elided_galley(
        ui,
        &opt.label,
        body_font,
        (right - label_left).max(0.0),
        crate::ui::text::Side::Trailing,
    );
    painter.galley(
        egui::pos2(label_left, rect.center().y - label.size().y / 2.0),
        label,
        colors.text_primary,
    );
}

/// Label wrapped to `max_w` by [`wrap_text`] with no line cap: every line of
/// the text is shown and the container grows to fit.
fn wrapped_label(ui: &mut egui::Ui, text: &str, font: FontId, color: egui::Color32, max_w: f32) {
    let lines = wrap_text(ui.ctx(), text, font.clone(), max_w, None);
    ui.add(
        egui::Label::new(RichText::new(lines.join("\n")).font(font).color(color))
            .wrap_mode(egui::TextWrapMode::Extend),
    );
}

trait ViewportRectFallback {
    #[allow(non_snake_case)]
    fn Viewport_rect_fallback(&self) -> Rect;
}

impl ViewportRectFallback for egui::Context {
    fn Viewport_rect_fallback(&self) -> Rect {
        self.input(|i| i.Viewport_rect())
    }
}

trait InputViewportRect {
    #[allow(non_snake_case)]
    fn Viewport_rect(&self) -> Rect;
}

impl InputViewportRect for egui::InputState {
    fn Viewport_rect(&self) -> Rect {
        self.content_rect()
    }
}
